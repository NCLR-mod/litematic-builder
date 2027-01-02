//! 客户端本地能力：自己读投影文件、在世界里画全息蓝图、屏幕小面板。
//!
//! 0.8.0：不再用木棍 / 原版箱子菜单当入口。进世界后左上角有一个「投影」按钮，
//! 点开就是本地面板：选投影、开关预览、翻层、整栋/单层，以及给服务端发开始/停止指令。
//! 真正铺方块、扣材料、强制加载区块仍由服务端完成（单机，或服务器也装了同一个 hmod）。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use mod_api::prelude::*;
use mod_api::{
    BlockState, BlockFace, ClipBlock, ClipFluid, CrosshairTarget, Camera, CameraPoseEvent, CameraType, CameraTypeCycleEvent, ClientHost, ClientTickPostEvent, EntityRef, Hand, LevelRef, HostBlockStates, InteractionAttempt, InteractionKey, InteractionKeyMappingTriggeredEvent, ItemKey, ConfigPath, ConfigEntryKind, ConfigFiles, DataFileImport, DrawContext, Flow, GuiLayer, GuiLayerDrawEvent,
    GuiLayerPlacement, GuiRenderPostEvent, MouseScrollingEvent, MovementInputEvent, RegisterGuiLayersEvent, SubmitCustomGeometryEvent, Text,
    ModelInstance, ModelRef, TouchInputEvent, WorldDepth, WorldLine, WorldQuad,
    LightCoords, Overlay,
};

use crate::litematic::{Parser, Run};

/// 预览面板图层 id
pub const LAYER_ID: &str = "litematic_builder:preview";
const DATA_DIR: &str = "schematics";
/// 客户端每次 tick 解析用掉的工作量（单位≈1ns，客户端 tick 50 ms 里很安全）
const PARSE_BUDGET: i64 = 100_000;
/// 一帧最多画多少个面（引擎每视图 4096）
const MAX_QUADS: usize = 3600;
/// 预览最多保留多少段方块（约 4 MB；超了才会丢段，普通超大型投影不会再截断）
const RUN_CAP: usize = 500_000;
/// 带贴图虚影最多画多少个方块实例（引擎每视图 16384，留一点余量）
const TEXTURED_CAP: usize = 15_500;
/// 每帧选最近区域时，相机移动超过这个格数（按相机位置除 4 的格子）才重新筛选
const PREVIEW_SELECT_CELL: f64 = 4.0;

/// 服务端有没有装同一个 mod（收到过它的面板通道就算有）
static SERVER_HERE: AtomicBool = AtomicBool::new(false);

/// 服务端发过面板通道（登录心跳或任务清单）→ 说明服务器也装了本 mod
pub fn mark_server_seen() {
    SERVER_HERE.store(true, Ordering::Relaxed);
}

pub fn server_here() -> bool {
    SERVER_HERE.load(Ordering::Relaxed)
}


/// 当前客户端所在维度；用来区分「同一次连接换维度」和「断开/换服务器」
static SERVER_DIM: Mutex<Option<String>> = Mutex::new(None);

/// 客户端进入新世界/新服务器：从标题/断开后加入时清掉上一局的「服务端已装模组」标记，
/// 否则单机玩过再进远程原版服会继续走服务端通道，自动放置发包回退永远不触发。
pub fn on_client_level_load(host: &dyn ClientHost, dimension: &str) {
    if lock_server_dim().is_some() { finish_layer_session(host); }
    clear_easy_hold();
    *lock(&LAYER_PASS)=None;
    *lock(&PLACED)=(None,PlacedCache::new(),PlacedScan::new());
    lock(&AUTO_PENDING).clear();
    lock(&VANILLA_PENDING).clear();
    *lock(&VERIFY)=None;
    let mut dim = lock_server_dim();
    if dim.is_none() {
        SERVER_HERE.store(false, Ordering::Relaxed);
        release_spirit_on_level_change(host);
        SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
        LAYOUT_LOADED.store(false, Ordering::Relaxed);
        // 换世界/换服后把自动功能复位，服务器模式下不会沿用单机开过的自动放置
        if let Some(ui) = lock(&UI).as_mut() {
            ui.auto_place = false;
            ui.auto_layer = false;
            ui.screen = Screen::Closed;
        }
    }
    *dim = Some(dimension.to_string());
}

/// 离开世界/服务器时清掉标记；同一次连接换维度时旧维度卸载不清。
pub fn on_client_level_unload(host: &dyn ClientHost, dimension: &str) {
    let mut dim = lock_server_dim();
    if dim.as_deref() == Some(dimension) {
        finish_layer_session(host);
        SERVER_HERE.store(false, Ordering::Relaxed);
        release_spirit_on_level_change(host);
        SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
        LAYOUT_LOADED.store(false, Ordering::Relaxed);
        *dim = None;
    }
}

fn lock_server_dim() -> std::sync::MutexGuard<'static, Option<String>> {
    SERVER_DIM.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Copy, Debug)]
struct GhostBox {
    x: u16,
    z: u16,
    len: u16,
    y0: u16,
    y1: u16,
    block: u16,
}

/// 客户端解析好的几何：只留非空气的段，按 y 分层
struct Model {
    name: String,
    size: [i32; 3],
    region_boxes: Option<Vec<([i32;3],[i32;3])>>,
    layers: Vec<Vec<Run>>,
    /// 调色板每一项的预览颜色（0xRRGGBB）
    colors: Vec<u32>,
    /// 整栋预览用的合并长方体（相同段在连续层里合成一根柱子）
    boxes: Vec<GhostBox>,
    /// 调色板每一项对应的原版贴图虚影模型下标（GHOST_MODEL_KEYS）
    palette_models: Vec<Option<u16>>,
    first: usize,
    last: usize,
    total: u64,
    /// 段数超上限被裁过（预览只是形状，不保证每格都画）
    simplified: bool,
    /// 材料清单：(方块名, 数量)，按数量从多到少
    materials: Vec<(String, u64)>,
    /// 调色板完整方块状态串（用于准星指向虚影时显示名称/ID/属性）
    palette: Vec<String>,
    /// 按 (x, z) 建索引的合并柱，用于 O(1) 判断某格是否有虚影方块
    box_cols: HashMap<(u16, u16), Vec<GhostBox>>,
}

struct Parsing {
    name: String,
    parser: Parser,
    ticks: u32,
    progress: String,
}

// One normalized inclusive local-coordinate range is shared by all ghost
// render and targeting paths. X/Z operate on the transformed model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayerMode { All, Single, Above, Below, Range }
impl LayerMode {
    fn next(self) -> Self { match self { Self::All=>Self::Single, Self::Single=>Self::Above, Self::Above=>Self::Below, Self::Below=>Self::Range, Self::Range=>Self::All } }
    fn name(self) -> &'static str { match self { Self::All=>"整栋", Self::Single=>"单层", Self::Above=>"此层及以上", Self::Below=>"此层及以下", Self::Range=>"层范围" } }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderSlice { axis: usize, min: usize, max: usize }
impl RenderSlice {
    fn new(size: [i32;3], axis: usize, mode: LayerMode, first: usize, last: usize) -> Self {
        let top=size[axis].saturating_sub(1).max(0) as usize;
        let a=first.min(top); let b=last.min(top);
        let (min,max)=match mode { LayerMode::All=>(0,top),LayerMode::Single=>(a,a),LayerMode::Above=>(a,top),LayerMode::Below=>(0,a),LayerMode::Range=>(a.min(b),a.max(b)) };
        Self{axis,min,max}
    }
    fn contains(self,x:usize,y:usize,z:usize)->bool { let v=[x,y,z][self.axis]; (self.min..=self.max).contains(&v) }
    fn allowed_run(self,x:u16,y:usize,z:u16,len:u16)->Option<(i32,i32)> {
        if len==0{return None}
        if self.axis==0 {
            let start=self.min.max(x as usize); let end=(self.max+1).min(x as usize+len as usize);
            (start<end).then(||((start-x as usize) as i32,(end-x as usize) as i32))
        } else {
            self.contains(x as usize,y,z as usize).then_some((0,len as i32))
        }
    }
    fn clip_box(self,b:&GhostBox)->Option<GhostBox> {
        let mut b=GhostBox{x:b.x,z:b.z,len:b.len,y0:b.y0,y1:b.y1,block:b.block};
        match self.axis {
            0=>{let lo=(b.x as usize).max(self.min);let hi=(b.x as usize+b.len as usize).min(self.max+1);if lo>=hi{return None} b.x=lo as u16;b.len=(hi-lo) as u16;},
            1=>{let lo=(b.y0 as usize).max(self.min);let hi=(b.y1 as usize).min(self.max+1);if lo>=hi{return None} b.y0=lo as u16;b.y1=hi as u16;},
            _=>{if !(self.min..=self.max).contains(&(b.z as usize)){return None}}
        }
        Some(b)
    }
}
#[derive(Clone)]
struct Ui {
    page: usize,
    pick: usize,
    layer: usize,
    layer_mode: LayerMode,
    layer_axis: usize,
    layer_end: usize,
    preview: bool,
    config_tab: u8,
    layer_from_config:bool,
    show_blocks:bool,
    show_verifier:bool,
    show_outline:bool,
    show_info:bool,
    original_colors:bool,
    /// 0=关（只显示左上角按钮），其余是当前全屏页面
    screen: Screen,
    position_edit: bool, // transient HUD only: never capture movement
    position_advanced: bool,
    /// 选区模式按钮的显示状态：0 简易 / 1 高级
    selection_advanced: bool,
    /// 虚影不透明度档位：0=45% 1=65% 2=82%
    alpha_slot: u8,
    /// 材料清单页
    mat_page: usize,
    /// 保存当前建筑的宽/高/长（水平 X、垂直 Y、水平 Z）
    save_w: i32,
    save_h: i32,
    save_d: i32,
    /// 保存区域中心：false=玩家为中心 true=准星方块为中心
    save_aim: bool,
    /// 保存区域精确坐标边界（min/max，由准星确认的 3 个点算出）
    save_min: [i32; 3],
    save_max: [i32; 3],
    /// 保存选区调整步长（1 / 4 / 16 格）
    save_step: i32,
    /// 准星确认的 3 个点：p1/p2 定水平大小，p3 定高度上限
    save_p1: Option<[i32; 3]>,
    save_p2: Option<[i32; 3]>,
    save_p3: Option<[i32; 3]>,
    /// 正在进行「保存当前建筑」的 3 点选点流程（关闭菜单后左上角会出现「记②/记③」快选按钮）
    save_flow: bool,
    /// 角点选区：第一个角点（准星选中的方块坐标）
    corner_a: Option<[i32; 3]>,
    /// 材料清单：隐藏已经不缺的材料
    hide_full: bool,
    /// 正在设置替换的原始方块名
    replace_target: String,
    /// 逐格慢速搭建：每次只放 1 格（创造模式也可用来测试）
    slow: bool,
    /// 手持与虚影对应的方块时，准星指着就自动放上去
    auto_place: bool,
    auto_use_hold: bool,
    placement_restriction: bool,
    main_page: u8,
    /// 分层搭建：当前层全部放完后自动翻到下一层继续自动放置
    auto_layer: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Closed,
    Main,
    Files,
    Placement,
    Config,
    Manager,
    Tasks,
    Region,
    Browser,
    Materials,
    Layer,
    Auto,
    Save,
    Replace,
    Verifier,
}

impl Ui {
    fn slice(&self,model:&Model)->RenderSlice { RenderSlice::new(model.size,self.layer_axis,self.layer_mode,self.layer,self.layer_end) }
    fn single_y(&self)->bool { self.layer_mode==LayerMode::Single&&self.layer_axis==1 }
    fn mode_name(&self)->&'static str { self.layer_mode.name() }
    fn range_name(&self,model:&Model)->String {
        if self.layer_mode==LayerMode::All{return "整栋".into()}
        let s=self.slice(model); let axis=["X","Y","Z"][s.axis];
        format!("{} {} {}–{}",self.mode_name(),axis,s.min+1,s.max+1)
    }
}
impl Default for Ui {
    fn default() -> Self {
        Ui {
            page: 0,
            pick: 0,
            layer: 0,
            layer_mode: LayerMode::All,
            layer_axis: 1,
            layer_end: 0,
            preview: true,
            config_tab:0,layer_from_config:false,show_blocks:true,show_verifier:true,show_outline:true,show_info:true,original_colors:true,
            screen: Screen::Closed,
            position_edit: false,
            position_advanced: false,
            selection_advanced: false,
            alpha_slot: 1,
            mat_page: 0,
            save_w: 32,
            save_h: 32,
            save_d: 32,
            save_aim: false,
            save_min: [0, 0, 0],
            save_max: [-1, 0, 0],
            save_step: 1,
            save_p1: None,
            save_p2: None,
            save_p3: None,
            save_flow: false,
            corner_a: None,
            hide_full: false,
            replace_target: String::new(),
            slow: false,
            auto_place: false,
            auto_use_hold: true,
            placement_restriction: false,
            main_page: 0,
            auto_layer: true,
        }
    }
}

/// 锁中毒也照常拿回来用：wasm 里一次 panic 若把静态锁全毒化，后面每次
/// 调用都会连锁 panic，看起来就是「点一下就崩」。
fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|poison| poison.into_inner())
}

static MODEL: Mutex<Option<Arc<Model>>> = Mutex::new(None);
/// 每次模型被替换/清空时自增，避免缓存把新模型误认成旧模型
static MODEL_GEN: AtomicU32 = AtomicU32::new(0);
/// 超大型投影的虚影按「离相机最近」动态筛选：每组坐标按模型下标排好序
struct PreviewSelect {
    model_gen: u32,
    origin: [i32; 3],
    layer: RenderSlice,
    cam_cell: [i32; 3],
    groups: Vec<(u16, Vec<(u16, u16, u16,u8)>)>,
    shown: usize,
    available: u64,
    complete: bool,
}
static PREVIEW_SELECT: Mutex<Option<PreviewSelect>> = Mutex::new(None);
/// 最近一次虚影覆盖统计（已显示格数, 可显示格数）
static PREVIEW_STAT: Mutex<(usize, u64)> = Mutex::new((0, 0));
/// 重进存档时服务端发来的上次投影恢复信息
#[derive(Clone)]
struct RestoreInfo {
    source: String,
    origin: [i32; 3],
    layer: i32,
}
static RESTORE: Mutex<Option<RestoreInfo>> = Mutex::new(None);
static LAST_SYNC: Mutex<Option<(String, [i32; 3], i32)>> = Mutex::new(None);
/// 已经和世界实际方块一致的虚影格（局部坐标）：渲染、瞄准、手持放置都跳过它们
#[derive(Clone, PartialEq)]
struct PlacedKey {
    name: String,
    origin: [i32; 3],
    rot: u8,
    mirror: bool,
}
// A fixed-size bitmap per 16^3 local section. Dense built structures
// need one bit per cell instead of a tree node per cell. Sparse or very
// large worlds still have a hard memory bound; only confirmed cells count.
const PLACED_SECTION_LIMIT: usize = 4096;
type LocalCell = (u16, u16, u16);
type SectionKey = (u16, u16, u16);
struct PlacedSection { bits: Box<[u64; 64]>, count: usize, stamp: u64 }
struct PlacedCache {
    sections: BTreeMap<SectionKey, PlacedSection>,
    recent: BTreeSet<(u64, SectionKey)>,
    count: usize,
    stamp: u64,
    limit: usize,
    evicted: bool,
}
impl PlacedCache {
    const fn new() -> Self { Self::with_limit(PLACED_SECTION_LIMIT) }
    const fn with_limit(limit: usize) -> Self {
        Self { sections: BTreeMap::new(), recent: BTreeSet::new(), count: 0, stamp: 0, limit, evicted: false }
    }
    fn key_bit(&(x,y,z): &LocalCell) -> (SectionKey, usize, u64) {
        let bit = usize::from(x%16) + usize::from(z%16)*16 + usize::from(y%16)*256;
        ((x/16,y/16,z/16), bit/64, 1u64 << (bit%64))
    }
    fn contains(&self, cell: &LocalCell) -> bool {
        let (key, word, mask) = Self::key_bit(cell);
        self.sections.get(&key).is_some_and(|section| section.bits[word]&mask != 0)
    }
    fn len(&self) -> usize { self.count }
    fn set(&mut self, cell: LocalCell, confirmed: bool) {
        let (key, word, mask) = Self::key_bit(&cell);
        if !self.sections.contains_key(&key) {
            if !confirmed || self.limit == 0 { return; }
            if self.sections.len() == self.limit {
                if let Some((_, oldest)) = self.recent.pop_first() {
                    if let Some(section) = self.sections.remove(&oldest) { self.count -= section.count; }
                    self.evicted = true;
                }
            }
            self.sections.insert(key, PlacedSection { bits: Box::new([0;64]), count:0, stamp:0 });
        }
        let section = self.sections.get_mut(&key).unwrap();
        self.recent.remove(&(section.stamp,key));
        let before = section.bits[word]&mask != 0;
        if confirmed && !before {
            section.bits[word] |= mask; section.count += 1; self.count += 1;
        } else if !confirmed && before {
            section.bits[word] &= !mask; section.count -= 1; self.count -= 1;
        }
        if section.count == 0 {
            self.sections.remove(&key);
        } else {
            self.stamp = self.stamp.saturating_add(1);
            section.stamp = self.stamp;
            self.recent.insert((section.stamp,key));
        }
    }
}
#[derive(Default)]
struct PlacedScan { layer: usize, run: usize, dx: u16, near: usize }
impl PlacedScan {
    const fn new() -> Self { Self { layer:0,run:0,dx:0,near:0 } }
    // One bounded step through the original compressed runs: even a huge
    // empty layer or a long run does not require allocating any cell array.
    fn next_global(&mut self, layers: &[Vec<Run>]) -> Option<(LocalCell,u16)> {
        let Some(row) = layers.get(self.layer) else { self.layer=0; self.run=0; self.dx=0; return None; };
        let Some(run) = row.get(self.run) else { self.layer+=1; self.run=0; self.dx=0; return None; };
        if self.dx >= run.len { self.run+=1; self.dx=0; return None; }
        let x = run.x.checked_add(self.dx);
        self.dx += 1;
        if self.dx >= run.len { self.run+=1; self.dx=0; }
        Some(((x?,u16::try_from(self.layer).ok()?,run.z),run.block))
    }
    // Revisit the player's immediate building area in parallel with the
    // cyclic global pass, so manual placement/removal far into a large file
    // does not have to wait for hundreds of thousands of earlier cells.
    fn next_near(&mut self, model: &Model, center: [i32;3]) -> Option<(LocalCell,u16)> {
        const WIDTH: usize = 13;
        let n = self.near;
        self.near = (n+1)%(WIDTH*WIDTH*WIDTH);
        let x = center[0].saturating_add((n%WIDTH) as i32-6);
        let z = center[2].saturating_add(((n/WIDTH)%WIDTH) as i32-6);
        let y = center[1].saturating_add((n/(WIDTH*WIDTH)) as i32-6);
        if [x,y,z].into_iter().zip(model.size).any(|(v,extent)| v<0 || v>=extent) { return None; }
        let (x,y,z) = (u16::try_from(x).ok()?,u16::try_from(y).ok()?,u16::try_from(z).ok()?);
        Some(((x,y,z),ghost_block_at(model,x,y,z)?))
    }
}
static PLACED: Mutex<(Option<PlacedKey>, PlacedCache, PlacedScan)> =
    Mutex::new((None, PlacedCache::new(), PlacedScan::new()));
/// 调色板解析缓存：方块状态 / 对应物品（避免每 tick 每格重复字符串转状态）
static PALETTE_STATES: Mutex<Option<(String, Vec<Option<BlockState>>)>> = Mutex::new(None);
static PALETTE_ITEMS: Mutex<Option<(String, Vec<Option<ItemKey>>)>> = Mutex::new(None);
/// 刚发给服务端、等世界回写的自动放置格：((局部坐标), 世界坐标, 调色板下标, 发送 tick)
static AUTO_PENDING: Mutex<Vec<((u16, u16, u16), [i32; 3], u16, u32, BlockState)>> = Mutex::new(Vec::new());

// A completed schematic cell must match its resolved full state, not only its block type.
fn state_matches<T: PartialEq>(actual: Option<T>, expected: Option<T>) -> bool {
    matches!((actual, expected), (Some(actual), Some(expected)) if actual == expected)
}

#[cfg(test)]
#[test]
fn full_state_match_rejects_wrong_facing_and_unknown_registry_entries() {
    assert!(state_matches(Some(("stairs", "north", "bottom")), Some(("stairs", "north", "bottom"))));
    assert!(!state_matches(Some(("stairs", "north", "bottom")), Some(("stairs", "east", "bottom"))));
    assert!(!state_matches(Some(("stairs", "north", "bottom")), Some(("stairs", "north", "top"))));
    assert!(!state_matches(Some(1), None));
    assert!(!state_matches(None, Some(1)));
    assert!(!state_matches::<u32>(None, None));
}

fn palette_states(host: &dyn ClientHost, model: &Model) -> Vec<Option<BlockState>> {
    let mut cache = lock(&PALETTE_STATES);
    let fresh = cache.as_ref().is_some_and(|(name, _)| name == &model.name);
    if !fresh {
        let list: Vec<Option<BlockState>> = model
            .palette
            .iter()
            .map(|text| if text.is_empty() { None } else { host.block_state_id(text) })
            .collect();
        *cache = Some((model.name.clone(), list));
    }
    cache.as_ref().map(|(_, list)| list.clone()).unwrap_or_default()
}

fn palette_item_list(host: &dyn ClientHost, model: &Model) -> Vec<Option<ItemKey>> {
    let mut cache = lock(&PALETTE_ITEMS);
    let fresh = cache.as_ref().is_some_and(|(name, _)| name == &model.name);
    if !fresh {
        let list: Vec<Option<ItemKey>> = model
            .palette
            .iter()
            .map(|text| {
                if text.is_empty() || crate::is_air_state(text) {
                    return None;
                }
                // 水/岩浆虚影对应水桶/岩浆桶，手持桶瞄准虚影即可自动放置水源
                if crate::is_fluid_state(text) {
                    return crate::hud::resolve_key_pub(host, text);
                }
                let state = host.block_state_id(text)?;
                // 服务器和个人存档功能保持一致：功能方块同样支持手持自动放置
                host.block_item(state.block())
            })
            .collect();
        *cache = Some((model.name.clone(), list));
    }
    cache.as_ref().map(|(_, list)| list.clone()).unwrap_or_default()
}

fn placed_key(model: &Model, origin: [i32; 3]) -> PlacedKey {
    PlacedKey {
        name: model.name.clone(),
        origin,
        rot: *lock(&ROT),
        mirror: *lock(&MIRROR),
    }
}

/// 每个客户端 tick 扫一小批投影格，记录世界里已经放对的格，虚影下次渲染自动消失
fn scan_placed_tick(host: &dyn ClientHost) {
    let Some(model) = lock(&MODEL).clone() else { return; };
    let Some(origin) = *lock(&ORIGIN) else { return; };
    let Some(player) = host.local_player() else { return; };
    let Some(level) = player.entity().level(host) else { return; };
    let key = placed_key(&model, origin);
    let states = palette_states(host, &model);
    let tick_now = TICK_NO.load(Ordering::Relaxed);
    let mut pending = lock(&AUTO_PENDING);
    let mut guard = lock(&PLACED);
    if guard.0.as_ref() != Some(&key) {
        *guard = (Some(key), PlacedCache::new(), PlacedScan::new());
    }
    // A response is valid only for the current schematic and origin.
    // A moved projection must never hide a cell based on an old packet.
    pending.retain(|(local, world, block, sent, before)| {
        if tick_now.wrapping_sub(*sent) > 20
            || !pending_matches_projection(&model,origin,*local,*world,*block)
        {
            lock(&VANILLA_PENDING).retain(|(p,_)|p!=world);
            return false;
        }
        if !level.is_loaded(host,*world) { return true; }
        let Some(actual) = level.block_state(host, *world) else { return true; };
        let Some(target) = states.get(*block as usize).copied().flatten() else { return true; };
        if state_matches(Some(actual),Some(target)) {
            guard.1.set(*local,true);
            lock(&VANILLA_PENDING).retain(|(p,_)|p!=world);
            false
        } else if actual!=*before && model.palette.get(*block as usize).is_some_and(|wanted|
            host.block_state_string(actual).is_some_and(|text|double_slab_merge_face(wanted,&text).is_some()))
        {
            // Confirm the first actual half without hiding the unfinished ghost.
            lock(&VANILLA_PENDING).retain(|(p,_)|p!=world);
            false
        } else { true }
    });
    drop(pending);
    let center = player.entity().eye_position(host).filter(|p|p.iter().all(|v|v.is_finite()))
        .map(|p| std::array::from_fn(|i|(p[i].floor() as i32).saturating_sub(origin[i])));
    // At most 32 global + 32 local attempts per tick, no unbounded world
    // queries. Only known loaded and actually matching full states count.
    let check = |local:LocalCell, block:u16, cache:&mut PlacedCache| {
        let Some(pos)=placed_world(origin,local) else { return; };
        if !level.is_loaded(host,pos) { return; }
        let Some(actual)=level.block_state(host,pos) else { return; };
        cache.set(local,state_matches(Some(actual),states.get(block as usize).copied().flatten()));
    };
    for _ in 0..32 {
        if let Some((local,block))=guard.2.next_global(&model.layers) { check(local,block,&mut guard.1); }
    }
    if let Some(center)=center {
        for _ in 0..32 {
            if let Some((local,block))=guard.2.next_near(&model,center) { check(local,block,&mut guard.1); }
        }
    }

}

fn placed_world(origin:[i32;3],(x,y,z):LocalCell)->Option<[i32;3]> {
    Some([origin[0].checked_add(i32::from(x))?, origin[1].checked_add(i32::from(y))?, origin[2].checked_add(i32::from(z))?])
}

fn pending_matches_projection(model:&Model,origin:[i32;3],local:LocalCell,world:[i32;3],block:u16)->bool {
    placed_world(origin,local)==Some(world) && ghost_block_at(model,local.0,local.1,local.2)==Some(block)
}

#[cfg(test)]
#[test]
fn placed_section_cache_counts_bits_and_evicts_least_recent_section() {
    let mut cache=PlacedCache::with_limit(2);
    for y in 0..16 { for z in 0..16 { for x in 0..16 { cache.set((x,y,z),true); }}}
    assert_eq!(cache.len(),4096);
    assert_eq!(cache.sections.len(),1);
    cache.set((15,15,15),true); assert_eq!(cache.len(),4096);
    cache.set((15,15,15),false); assert_eq!(cache.len(),4095);
    assert!(!cache.contains(&(15,15,15)));
    cache.set((16,0,0),true);
    cache.set((0,0,0),true); // refresh the dense section
    cache.set((32,0,0),true);
    assert!(cache.evicted);
    assert_eq!(cache.sections.len(),2);
    assert!(!cache.contains(&(16,0,0)));
    assert!(cache.contains(&(0,0,0)) && cache.contains(&(32,0,0)));
    assert_eq!(cache.len(),4096);
    cache.set((32,0,0),false);
    cache.set((44,44,44),false);
    assert_eq!(cache.len(),4095);
    assert_eq!(cache.sections.len(),1);
}

#[cfg(test)]
#[test]
fn placed_scan_reaches_far_cells_without_flattening_and_rejects_stale_origin() {
    use crate::litematic::Structure;
    let model=build_model("placed-scan",Structure{
        size:[100,32,100],region_boxes:None,
        palette:vec!["minecraft:stone_slab[type=double]".into()],
        layers:(0..32).map(|y|if y==0{vec![]}else{(0..100).map(|z|Run{x:0,z,len:100,block:0}).collect()}).collect(),
        regions:1,blocks:310_000,
    },false);
    let mut scan=PlacedScan::new();
    let mut count=0;
    let mut last=None;
    for _ in 0..310_100 {
        if let Some((local,block))=scan.next_global(&model.layers) {
            count+=1; last=Some(local); assert_eq!(block,0);
            if count==310_000 { break; }
        }
    }
    assert_eq!(count,310_000);
    assert_eq!(last,Some((99,31,99)));
    let mut nearby=BTreeSet::new();
    for _ in 0..13*13*13 {
        if let Some((local,_))=scan.next_near(&model,[95,31,95]) { nearby.insert(local); }
    }
    assert!(nearby.contains(&(99,31,99)));
    assert!(!nearby.contains(&(0,1,0)));
    let local=(99,31,99);
    let origin=[-120,-60,-120];
    let world=placed_world(origin,local).unwrap();
    assert!(pending_matches_projection(&model,origin,local,world,0));
    assert!(!pending_matches_projection(&model,[-119,-60,-120],local,world,0));
    assert!(!pending_matches_projection(&model,origin,local,world,1));
    assert!(placed_world([i32::MAX,0,0],(1,0,0)).is_none());
    assert_eq!(model.total,310_000);
    assert_eq!(local_need_base(&model),vec![("minecraft:stone_slab".into(),620_000)]);
}

/// 某个局部投影格是否已经在世界里放好
fn ghost_is_placed(model: &Model, origin: [i32; 3], lx: u16, ly: u16, lz: u16) -> bool {
    let key = placed_key(model, origin);
    let guard = lock(&PLACED);
    guard.0.as_ref() == Some(&key) && guard.1.contains(&(lx, ly, lz))
}
/// 资源加载后解析好的原版贴图虚影模型句柄（与 GHOST_MODEL_KEYS 同序）
static GHOST_REFS: Mutex<Vec<Option<ModelRef>>> = Mutex::new(Vec::new());
/// 服务端推来的材料清单（含已有一栏和替换/忽略状态）
static MAT_LIST: Mutex<Option<crate::bridge::MatList>> = Mutex::new(None);
/// 准星当前指着的虚影方块：绝对坐标 + 调色板下标
static AIM_GHOST: Mutex<Option<([i32; 3], u16)>> = Mutex::new(None);
/// 准星虚影每帧 DDA 太费：同一客户端 tick 内只重算一次
static AIM_TICK: Mutex<u32> = Mutex::new(u32::MAX);
/// 手持自动放置速度额度：每次只放 1 格
static AUTO_CREDIT: Mutex<u32> = Mutex::new(0);
/// 原版 Minecraft.handleKeybinds 按住右键的间隔：放置后 use_delay = 4，即每 4 tick 放 1 格（约 5 格/秒）
static AUTO_COOLDOWN: Mutex<u32> = Mutex::new(0);
/// Native vanilla servers retain their four-tick use cadence. Our existing
/// server-assisted path can request another cell after two ticks, only
/// when the previous real block placement was confirmed.
fn placement_cooldown(assisted:bool)->u32{if assisted{2}else{4}}
#[test]fn assisted_placement_is_faster_without_changing_vanilla_cadence(){
    assert_eq!(placement_cooldown(true),2);assert_eq!(placement_cooldown(false),4);
}
// Easy Place is armed by the initial use press on an actual visible schematic
// cell, not by later sweeping a held mouse button across a blueprint.
static EASY_HOLD: Mutex<Option<bool>> = Mutex::new(None);
static EASY_PICK_SENT: Mutex<Option<u32>> = Mutex::new(None);
// Native pixel taps are genuine Press events but need not leave key.use
// held. Capture one scoped click, never an unbounded queue or a new target
// after release. A short lifetime permits a native inventory-slot change.
const EASY_PRESS_TTL: u32 = 8;
#[derive(Clone,Copy)]
struct EasyPress {
    target: PlaceTarget, origin:[i32;3], generation:u32, slice:RenderSlice, tick:u32,
}
impl EasyPress {
    fn valid_scope(self,origin:[i32;3],generation:u32,slice:RenderSlice,tick:u32)->bool {
        self.origin==origin&&self.generation==generation&&self.slice==slice
            &&tick.wrapping_sub(self.tick)<=EASY_PRESS_TTL
    }
}
static EASY_PRESS: Mutex<Option<EasyPress>> = Mutex::new(None);
fn clear_easy_hold(){*lock(&EASY_HOLD)=None;*lock(&EASY_PICK_SENT)=None;*lock(&EASY_PRESS)=None;}
fn use_down(host:&dyn ClientHost)->bool {
    host.mapping("key.use").ok().flatten().is_some_and(|m|m.down)
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum EasyGate{Reset,Wait,Active}
fn easy_gate(held:bool,armed:Option<bool>,press:bool)->EasyGate{
    if !held&&!press{EasyGate::Reset}
    else if armed==Some(true){EasyGate::Active}
    else{EasyGate::Wait}
}
fn fresh_easy_press(tick:u32)->Option<EasyPress>{
    let mut p=lock(&EASY_PRESS);
    if p.is_some_and(|p|tick.wrapping_sub(p.tick)>EASY_PRESS_TTL){*p=None;}
    *p
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum PickPlan{Ready,Select(u8),Swap(u8,u8),Missing}
fn plan_pick<T:Copy+PartialEq>(items:&[Option<T>],selected:u8,required:T)->PickPlan{
    let sel=usize::from(selected);
    if sel>=9||items.len()<36{return PickPlan::Missing}
    if items[sel]==Some(required){return PickPlan::Ready}
    if let Some(i)=items[..9].iter().position(|v|*v==Some(required)){return PickPlan::Select(i as u8)}
    let Some(i)=items[9..36].iter().position(|v|*v==Some(required))else{return PickPlan::Missing};
    let dst=if items[sel].is_none(){sel}else{items[..9].iter().position(Option::is_none).unwrap_or(sel)};
    PickPlan::Swap((i+9)as u8,dst as u8)
}
fn easy_pick_ready(host:&mut dyn ClientHost,required:ItemKey,tick:u32)->bool{
    if lock(&EASY_PICK_SENT).is_some_and(|sent|tick.wrapping_sub(sent)<2){return false}
    let (Some(inv),Some(selected))=(host.local_inventory(),host.local_selected_slot())else{return false};
    let items:Vec<_>=inv.iter().map(|v|v.as_ref().filter(|st|st.count()>0).map(|st|st.item())).collect();
    match plan_pick(&items,selected,required){
        PickPlan::Ready=>held_item_key(host)==Some(required),
        PickPlan::Missing=>false,
        PickPlan::Select(slot)=>{
            *lock(&EASY_PICK_SENT)=Some(tick);
            if host.select_hotbar_slot(slot).is_err(){*lock(&EASY_HOLD)=Some(false);}
            false
        }
        PickPlan::Swap(from,to)=>{
            // Native inventory SWAP uses the actual player menu and server
            // clicks; never create stacks or alter item components locally.
            *lock(&EASY_PICK_SENT)=Some(tick);
            if !host.swap_inventory_slots(from,to){*lock(&EASY_HOLD)=Some(false);return false}
            let received=host.local_inventory().and_then(|v|v.get(usize::from(to)).cloned().flatten())
                .is_some_and(|st|st.count()>0&&st.item()==required);
            if !received||host.select_hotbar_slot(to).is_err(){*lock(&EASY_HOLD)=Some(false);}
            // The actual selected-item packet is sent by the native client;
            // allow it to flush before sending our normal use interaction.
            false
        }
    }
}
fn strict_view(host:&dyn ClientHost)->Option<([f64;3],f32,f32)>{
    let local=host.local_player()?;
    let eye=local.entity().eye_position(host)?;
    let [yaw,pitch]=host.local_rotation()?;
    if !eye.iter().all(|v|v.is_finite())||!yaw.is_finite()||!pitch.is_finite(){return None}
    Some((eye,yaw,pitch))
}
fn direction_to_hit(eye:[f64;3],point:[f64;3])->Option<(f32,f32)> {
    let [dx,dy,dz]=std::array::from_fn(|i|point[i]-eye[i]);
    if ![dx,dy,dz].iter().all(|v|v.is_finite())||dx*dx+dy*dy+dz*dz<1e-12{return None}
    Some(((-dx).atan2(dz).to_degrees() as f32,(-dy).atan2(dx.hypot(dz)).to_degrees() as f32))
}
/// The native crosshair can temporarily point at an off-centre touch ray
/// during a Press. An entity must keep vanilla interaction. Without a hit,
/// a one-shot tap has no exposed ray in this SDK: do not guess its target.
/// A held mapping may still use the ordinary centred view on a miss.
fn native_use_view(host:&dyn ClientHost,allow_center_miss:bool)->Option<([f64;3],f32,f32)> {
    let (eye,yaw,pitch)=strict_view(host)?;
    match host.crosshair_target(){
        Some(CrosshairTarget::Block{hit,..})=>{
            let (yaw,pitch)=direction_to_hit(eye,hit.point)?;
            Some((eye,yaw,pitch))
        },
        Some(_)=>None,
        None if allow_center_miss=>Some((eye,yaw,pitch)),
        None=>None,
    }
}

fn press_target_available(host:&dyn ClientHost,model:&Model,press:EasyPress,eye:[f64;3])->bool {
    let target=press.target;
    let local=std::array::from_fn::<i32,3,_>(|i|target.world[i].saturating_sub(press.origin[i]));
    let (Ok(x),Ok(y),Ok(z))=(u16::try_from(local[0]),u16::try_from(local[1]),u16::try_from(local[2]))else{return false};
    if !pending_matches_projection(model,press.origin,(x,y,z),target.world,target.block)
        || !press.slice.contains(x as usize,y as usize,z as usize){return false}
    let d2=(0..3).map(|i|(f64::from(target.world[i])+0.5-eye[i]).powi(2)).sum::<f64>();
    if !d2.is_finite()||d2>AUTO_REACH*AUTO_REACH{return false}
    let Some(level)=host.local_player().and_then(|p|p.entity().level(host))else{return false};
    if !level.is_loaded(host,target.world){return false}
    let Some(actual)=level.block_state(host,target.world)else{return false};
    let Some(expected)=palette_states(host,model).get(target.block as usize).copied().flatten()else{return false};
    !state_matches(Some(actual),Some(expected))&&auto_cell_available(host,model,target.block,actual)
        &&easy_visible(host,model,target,eye)
}

#[cfg(test)]
#[test]
fn easy_gate_preserves_one_released_press_and_never_rearms_invalid_hold(){
    assert_eq!(easy_gate(false,Some(true),true),EasyGate::Active);
    assert_eq!(easy_gate(false,Some(true),false),EasyGate::Reset);
    assert_eq!(easy_gate(true,Some(true),false),EasyGate::Active);
    assert_eq!(easy_gate(true,Some(false),false),EasyGate::Wait);
    assert_eq!(easy_gate(true,None,false),EasyGate::Wait);
    assert_eq!(easy_gate(false,Some(false),true),EasyGate::Wait);
}

#[cfg(test)]
#[test]
fn native_touch_hit_direction_and_bounded_single_press_scope() {
    assert_eq!(direction_to_hit([0.,0.,0.],[0.,0.,1.]),Some((-0.,-0.)));
    assert!((direction_to_hit([0.,0.,0.],[1.,0.,1.]).unwrap().0+45.).abs()<0.001);
    assert!((direction_to_hit([0.,0.,0.],[0.,1.,1.]).unwrap().1+45.).abs()<0.001);
    assert!(direction_to_hit([0.;3],[0.;3]).is_none());
    assert!(direction_to_hit([0.;3],[f64::NAN,0.,0.]).is_none());
    let slice=RenderSlice::new([8,8,8],1,LayerMode::Single,2,2);
    let p=EasyPress{target:PlaceTarget{world:[1,2,3],block:0},origin:[0,0,0],generation:7,slice,tick:u32::MAX-2};
    assert!(p.valid_scope([0,0,0],7,slice,3));
    assert!(!p.valid_scope([0,0,0],7,slice,6)); // exceeds eight ticks, even across wrap
    assert!(!p.valid_scope([1,0,0],7,slice,3));
    assert!(!p.valid_scope([0,0,0],8,slice,3));
    assert!(!p.valid_scope([0,0,0],7,RenderSlice::new([8,8,8],1,LayerMode::Single,3,3),3));
}
fn easy_visible(host:&dyn ClientHost,model:&Model,target:PlaceTarget,eye:[f64;3])->bool{
    let Some(level)=host.local_player().and_then(|p|p.entity().level(host))else{return false};
    let pos=target.world;
    if !level.is_loaded(host,pos){return false}
    let Some(state)=level.block_state(host,pos)else{return false};
    if host.block_states().replaceable(state)!=Some(true){
        let Some(text)=host.block_state_string(state)else{return false};
        let Some(wanted)=model.palette.get(target.block as usize)else{return false};
        let Some(face)=double_slab_merge_face(wanted,&text)else{return false};
        return visible_slab_face(host,level,pos,eye,face).is_some()
    }
    let center=pos.map(|v|f64::from(v)+0.5);
    level.clip(host,eye,center,ClipBlock::Collider,ClipFluid::None)
        .is_some_and(|hit|hit.miss||hit.block==pos)
}

#[cfg(test)]
#[test]fn easy_place_prefers_matching_hotbar_and_native_swap_into_free_slot(){
    let mut slots=[None::<u8>;36];
    slots[11]=Some(3);slots[4]=Some(8);
    assert_eq!(plan_pick(&slots,4,3),PickPlan::Swap(11,0));
    slots[4]=None;assert_eq!(plan_pick(&slots,4,3),PickPlan::Swap(11,4));
    slots[6]=Some(3);assert_eq!(plan_pick(&slots,4,3),PickPlan::Select(6));
    assert_eq!(plan_pick(&slots,6,3),PickPlan::Ready);
    assert_eq!(plan_pick(&slots,6,9),PickPlan::Missing);
    assert_eq!(plan_pick(&slots,9,3),PickPlan::Missing);
}

/// 生存模式方块交互触距（从玩家眼睛到方块中心，原版 4.5 格，留 0.05 浮点余量）
const AUTO_REACH: f64 = 4.55;

/// 取本地玩家真实眼睛位置（第三人称时相机在人物身后，不能拿相机位置当触距起点）
fn player_reach_eye(host: &dyn ClientHost, fallback: [f64; 3]) -> [f64; 3] {
    host.local_player()
        .and_then(|p| p.entity().eye_position(host))
        .unwrap_or(fallback)
}
/// 当前材料/替换表格页可显示的行数（由 draw 计算）
static MAT_VISIBLE_ROWS: Mutex<usize> = Mutex::new(8);
/// 材料/替换列表的滚动行号（单页滑动查看）
static MAT_SCROLL: Mutex<usize> = Mutex::new(0);
/// 材料/替换列表当前可滑动区域（GUI 像素）
static MAT_RECT: Mutex<[f32; 4]> = Mutex::new([0.0; 4]);
/// 列表拖动状态（触屏上下滑动）
#[derive(Clone, Copy)]
struct DragState {
    id: u64,
    last_y: f32,
    accum: f32,
}
static DRAG: Mutex<Option<DragState>> = Mutex::new(None);
/// 悬浮「投影」按钮拖动状态
#[derive(Clone, Copy)]
struct TabDrag {
    id: u64,
    start: [f32; 2],
    origin: [f32; 2],
    moved: bool,
}
static TAB_DRAG: Mutex<Option<TabDrag>> = Mutex::new(None);
/// 悬浮「投影」按钮左上角（GUI 像素）；None = 默认左上角
static TAB_POS: Mutex<Option<[f32; 2]>> = Mutex::new(None);
/// 界面布局文件是否已读入 / 是否有待写入的改动
static LAYOUT_LOADED: AtomicBool = AtomicBool::new(false);
static LAYOUT_DIRTY: AtomicBool = AtomicBool::new(false);
/// 旋转/镜像重载时保留落点：记录旧落点与旧尺寸（重载完成时按中心对齐换算新落点）
static PRESERVE_ORIGIN: Mutex<Option<([i32; 3], [i32; 3])>> = Mutex::new(None);

pub fn on_mat_list(list: crate::bridge::MatList) {
    *lock(&MAT_LIST) = Some(list);
}

pub fn set_ghost_refs(refs: Vec<Option<ModelRef>>) {
    *lock(&GHOST_REFS) = refs;
}
static PARSING: Mutex<Option<Parsing>> = Mutex::new(None);
static UI: Mutex<Option<Ui>> = Mutex::new(None);
static FILES: Mutex<Option<Vec<String>>> = Mutex::new(None);
/// 面板上显示的一句话状态（错误优先），tick/输入里更新
static STATUS: Mutex<Option<(String, bool)>> = Mutex::new(None);
/// 选了但还没开始读：文件名放这儿，tick 里再读盘
static WANT: Mutex<Option<String>> = Mutex::new(None);
/// 需要刷新文件列表
static WANT_LIST: AtomicBool = AtomicBool::new(false);
/// tick 计数（列表重试用）
static TICK_NO: AtomicU32 = AtomicU32::new(0);
/// 面板矩形（GUI 像素）
static RECT: Mutex<[f32; 4]> = Mutex::new([0.0; 4]);
/// 菜单矩形
static MENU_RECT: Mutex<[f32; 4]> = Mutex::new([0.0; 4]);
/// 所有可点区域：面板按钮、菜单行、翻页、关闭
static HITS: Mutex<Vec<(Target, [f32; 4])>> = Mutex::new(Vec::new());
/// 按下的是哪个目标、哪根手指
static PRESS: Mutex<Option<(u64, Target)>> = Mutex::new(None);
/// 位置调整按钮长按连发：(目标, 起始 tick, 上次触发 tick)
static REPEAT_HOLD: Mutex<Option<(Target, u32, u32)>> = Mutex::new(None);
/// 屏幕尺寸
static SCREEN: Mutex<[f32; 2]> = Mutex::new([0.0; 2]);
/// 手指/光标的最后位置，只用来做悬停配色
static CURSOR: Mutex<[f32; 2]> = Mutex::new([0.0; 2]);
/// 投影落脚点：完整包围盒最小角的绝对世界坐标。None = 还没定
static ORIGIN: Mutex<Option<[i32; 3]>> = Mutex::new(None);
/// 微调步长（格）
static STEP: Mutex<i32> = Mutex::new(1);
static ROT: Mutex<u8> = Mutex::new(0);
static MIRROR: Mutex<bool> = Mutex::new(false);

/// 位置调整「灵魂出窍」：纯客户端自由相机（服务器原版也能用，不改玩家游戏模式）。
/// 玩家身体留在原地不动，镜头从眼睛上方出发自由飞行；确认/取消时归还镜头。
struct SpiritState {
    saved_origin: [i32; 3],
    body: EntityRef,
    level: LevelRef,
    body_position: [f64; 3],
    previous: [f64; 3],
    current: [f64; 3],
    input: [f32; 3],
    sprint: bool,
    old_camera_type: CameraType,
    old_rotation: [f32; 2],
}
static SPIRIT: Mutex<Option<SpiritState>> = Mutex::new(None);
/// 刚在文件列表选中蓝图：解析完成后自动进入灵魂出窍调整位置
static SPIRIT_AFTER_LOAD: AtomicBool = AtomicBool::new(false);
/// 服务端通知「整栋搭建完成、已自动卸载投影」：清本地虚影后下一 tick 回执 action 22
static AUTO_UNLOAD_ACK: AtomicBool = AtomicBool::new(false);
/// 自动卸载时若正在灵魂出窍，先回执 action 21 让服务端恢复游戏模式
static AUTO_UNLOAD_HAD_SPIRIT: AtomicBool = AtomicBool::new(false);

/// 客户端逐 tick 增量校验：把虚影与落点处的真实世界逐格比对。
struct Verify {
    expected: HashMap<(i32, i32, i32), u16>,
    cursor: usize,
    volume: usize,
    missing: u32,
    wrong_block: u32,
    wrong_state: u32,
    extra: u32,
    unchecked: u32,
    done: bool,
    origin:[i32;3],
    results:VerifyResults,
    filter:VerifyFilter,
    page:usize,
}
static VERIFY: Mutex<Option<Verify>> = Mutex::new(None);

const VERIFY_GROUPS_PER_KIND:usize=128;
const VERIFY_MARKER_LIMIT:usize=300;
const VERIFY_CHUNK_RADIUS:i32=4;
type VerifyPos=[u16;3];
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum VerifyFilter { All, Kind(u8), Pair(u16) }
#[derive(Default)]
struct VerifyMarkers { buckets:BTreeMap<[i32;3],Vec<VerifyPos>> }
impl VerifyMarkers {
    fn add(&mut self,pos:VerifyPos) {
        let key=pos.map(|v|i32::from(v)/16);
        self.buckets.entry(key).or_default().push(pos);
    }
    fn first(&self)->Option<VerifyPos>{self.buckets.values().find_map(|v|v.first().copied())}
    fn nearby(&self,origin:[i32;3],cam:[f64;3],slice:RenderSlice,limit:usize)->Vec<VerifyPos>{
        if limit==0||self.buckets.is_empty()||cam.iter().any(|v|!v.is_finite()){return Vec::new()}
        let center:[i32;3]=std::array::from_fn(|i|((cam[i]-f64::from(origin[i]))/16.).floor() as i32);
        let mut candidates=Vec::new();
        for dx in -VERIFY_CHUNK_RADIUS..=VERIFY_CHUNK_RADIUS {
          for dy in -VERIFY_CHUNK_RADIUS..=VERIFY_CHUNK_RADIUS {
            for dz in -VERIFY_CHUNK_RADIUS..=VERIFY_CHUNK_RADIUS {
              let key=[center[0].saturating_add(dx),center[1].saturating_add(dy),center[2].saturating_add(dz)];
              let lo=i64::from(key[slice.axis])*16;
              if lo+15<slice.min as i64||lo>slice.max as i64{continue}
              if let Some(cells)=self.buckets.get(&key) {candidates.push((dx*dx+dy*dy+dz*dz,key,cells));}
            }
          }
        }
        candidates.sort_unstable_by_key(|(d,key,_)|(*d,*key));
        let mut picked=Vec::with_capacity(limit);
        for (_,_,cells) in candidates {
            for &p in cells {
                if !slice.contains(p[0] as usize,p[1] as usize,p[2] as usize){continue}
                picked.push(p);
                if picked.len()==limit{return picked}
            }
        }
        picked
    }
}
struct VerifyGroup { kind:u8, expected:String, actual:String, count:u32, markers:VerifyMarkers }
struct VerifyResults {
    categories:[VerifyMarkers;4],
    groups:Vec<VerifyGroup>,
    lookup:[HashMap<String,HashMap<String,u16>>;4],
    tracked:[usize;4],
    ungrouped:[u32;4],
}
impl Default for VerifyResults {
    fn default()->Self{Self{categories:std::array::from_fn(|_|VerifyMarkers::default()),groups:Vec::new(),lookup:std::array::from_fn(|_|HashMap::new()),tracked:[0;4],ungrouped:[0;4]}}
}
impl VerifyResults {
    fn record(&mut self,kind:u8,pos:VerifyPos,expected:&str,actual:Option<&str>){
        let k=kind as usize;
        if k>=4{return}
        self.categories[k].add(pos);
        // Unknown state strings cannot be called an exact mismatch pair.
        let Some(actual)=actual.filter(|a|a.len()<=512&&expected.len()<=512&&!a.is_empty()&&!expected.is_empty())else{self.ungrouped[k]+=1;return};
        let found=self.lookup[k].get(expected).and_then(|a|a.get(actual)).copied();
        let id=if let Some(id)=found{id}else{
            if self.tracked[k]>=VERIFY_GROUPS_PER_KIND{self.ungrouped[k]+=1;return}
            let id=self.groups.len() as u16;
            self.lookup[k].entry(expected.to_owned()).or_default().insert(actual.to_owned(),id);
            self.groups.push(VerifyGroup{kind,expected:expected.to_owned(),actual:actual.to_owned(),count:0,markers:VerifyMarkers::default()});
            self.tracked[k]+=1;id
        };
        let group=&mut self.groups[id as usize];group.count+=1;group.markers.add(pos);
    }
    fn kind_of(&self,filter:VerifyFilter)->Option<u8>{match filter{VerifyFilter::All=>None,VerifyFilter::Kind(k) if k<4=>Some(k),VerifyFilter::Pair(i)=>self.groups.get(i as usize).map(|g|g.kind),_=>None}}
    fn listing(&self,filter:VerifyFilter)->Vec<u16>{
        let kind=self.kind_of(filter);
        self.groups.iter().enumerate().filter(|(_,g)|kind.is_none_or(|k|k==g.kind)).map(|(i,_)|i as u16).collect()
    }
    fn markers(&self,filter:VerifyFilter,origin:[i32;3],cam:[f64;3],slice:RenderSlice)->Vec<(VerifyPos,u8)>{
        match filter {
            VerifyFilter::Pair(i)=>self.groups.get(i as usize).map(|g|g.markers.nearby(origin,cam,slice,VERIFY_MARKER_LIMIT).into_iter().map(|p|(p,g.kind)).collect()).unwrap_or_default(),
            VerifyFilter::Kind(k)=>self.categories.get(k as usize).map(|b|b.nearby(origin,cam,slice,VERIFY_MARKER_LIMIT).into_iter().map(|p|(p,k)).collect()).unwrap_or_default(),
            VerifyFilter::All=>{
                let per=VERIFY_MARKER_LIMIT/4;
                let sets:[Vec<VerifyPos>;4]=std::array::from_fn(|k|self.categories[k].nearby(origin,cam,slice,VERIFY_MARKER_LIMIT));
                let mut out=Vec::with_capacity(VERIFY_MARKER_LIMIT);
                let mut seen=[0usize;4];
                for k in 0..4{for &p in sets[k].iter().take(per){out.push((p,k as u8));seen[k]+=1;}}
                while out.len()<VERIFY_MARKER_LIMIT {
                    let before=out.len();
                    for k in 0..4{
                        if out.len()==VERIFY_MARKER_LIMIT{break}
                        if let Some(&p)=sets[k].get(seen[k]){out.push((p,k as u8));seen[k]+=1;}
                    }
                    if before==out.len(){break}
                }
                out
            }
        }
    }
}


/// 客户端本地保存建筑：按世界坐标 XYZ 逐格读取（只读取已加载区块），
/// 分 tick 扫描后写成标准 .litematic，放到 schematics 目录；不依赖服务端模组。
struct ClientSaveJob {
    name: String,
    min: [i32; 3],
    size: [i32; 3],
    cursor: usize,
    total: usize,
    palette: Vec<String>,
    grid: Vec<u16>,
    state_cache: HashMap<BlockState, u16>,
    ticks: u32,
}
static CLIENT_SAVE: Mutex<Option<ClientSaveJob>> = Mutex::new(None);
/// 当前屏幕高度能放下的文件行数
static VISIBLE_ROWS: Mutex<usize> = Mutex::new(5);

// 版面（GUI 像素）
const MARGIN: f32 = 6.0;
const PAD: f32 = 8.0;
const ROW: f32 = 10.0;
const BTN_H: f32 = 20.0;
const BTN_GAP: f32 = 3.0;
const TAB_W: f32 = 58.0;
const TAB_H: f32 = 18.0;

const ACCENT: u32 = 0xFF7FD4FF;
const TEXT: u32 = 0xFFFFFFFF;
const DIM: u32 = 0xFFA8A8A8;
const OK: u32 = 0xFF6BE58C;
const MISS: u32 = 0xFFFF8080;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn {
    Toggle,
    Whole,
    LayerAxis,
    LayerEnd(i32),
    Prev,
    Next,
    Front,
    Center,
    Aim,
    AimCorner,
    Step,
    Alpha,
    MoveX(i32),
    MoveY(i32),
    MoveZ(i32),
    Rotate,
    Mirror,
    Verify,
    AutoLayer,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainBtn {
    PlaceList,
    Loaded,
    Load,
    RegionEditor,
    SelectionBrowser,
    SelectionMode,
    Config,
    Manager,
    Tasks,
    ToolMode,
    UnloadBlueprint,
    Materials,
    Verifier,
    Layer,
    Auto,
    SaveWorld,
    QuickBuild,
}

/// 可点击的目标
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Button(Btn),
    Main(MainBtn),
    MainPage(u8),
    ConfigTab(u8),
    ConfigToggle(u8),
    VerifyStart,
    VerifyFilter(VerifyFilter),
    VerifyPage(usize),
    /// 文件列表第几个文件（整表下标）
    Row(usize),
    Page(i32),
    Refresh,
    ImportNative,
    Unload,
    /// 左上角收起时的「投影」按钮
    Tab,
    /// 灵魂出窍调整位置：确认 / 取消
    SpiritConfirm,
    SpiritCancel,
    PositionOpen,
    PositionDone,
    PositionAdvanced,
    /// 返回上一级 / 返回游戏
    Back,
    Close,
    AutoStart,
    AutoStop,
    AutoSlow,
    AutoPlaceToggle,
    AutoUseMode,
    PlacementRestriction,
    QuickBuild,
    ChestBuild,
    MatIgnore(usize),
    MatReplace(usize),
    MatHideFull,
    ReplacePick(usize),
    ReplaceClear,
    SaveW,
    SaveH,
    SaveD,
    SaveStep(u8, i32),
    SaveAim,
    SaveCornerA,
    SaveCornerB,
    SaveCornerRun,
    SavePoint(u8),
    SaveReset,
    SaveRun,
    SaveBound(u8, bool, i32),
    SaveBoundsStep,
    MatPage(i32),
}

// ── 文件与解析 ────────────────────────────────────────────────────────

/// 递归往下扫几层（`schematics/` 里再套子目录也能找到）
const SCAN_DEPTH: u8 = 3;
/// 扫描诊断：列表为空时逐行显示在界面上（哪层目录、列出几项、原始错误）
static SCAN_NOTES: Mutex<Option<Vec<String>>> = Mutex::new(None);
static IMPORT_REQUEST:AtomicBool=AtomicBool::new(false);
static IMPORT_ACTIVE:AtomicBool=AtomicBool::new(false);
const NATIVE_IMPORT_MOD:&str="litematic_builder";
const NATIVE_IMPORT_EXT:&str="litematic";
/// Opening the platform picker is deferred to the client tick rather than
/// UI input dispatch. Done/Unavailable are consumed exactly once by the SDK.
fn poll_native_import(host:&dyn ClientHost){
    if IMPORT_REQUEST.swap(false,Ordering::Relaxed){
        if IMPORT_ACTIVE.load(Ordering::Relaxed){set_status("文件选择器已打开",false);}
        else if host.pick_data_files(NATIVE_IMPORT_MOD,&[NATIVE_IMPORT_EXT.to_owned()]){
            IMPORT_ACTIVE.store(true,Ordering::Relaxed);set_status("正在等待系统文件选择",false);
        }else{
            set_status("当前启动器无法打开原生文件选择器，可手动导入 .litematic",true);
        }
    }
    if !IMPORT_ACTIVE.load(Ordering::Relaxed){return}
    match host.data_file_import(NATIVE_IMPORT_MOD){
        DataFileImport::Picking=>{},
        DataFileImport::Done{copied}=>{
            IMPORT_ACTIVE.store(false,Ordering::Relaxed);
            if copied>0{
                WANT_LIST.store(true,Ordering::Relaxed);
                set_status(format!("已导入 {copied} 个蓝图，点文件名加载并进入定位"),false);
            }else{set_status("没有导入文件（已取消或文件不符合要求）",false);}
        }
        DataFileImport::Unavailable=>{
            IMPORT_ACTIVE.store(false,Ordering::Relaxed);set_status("系统文件选择器不可用",true);
        }
        _=>{IMPORT_ACTIVE.store(false,Ordering::Relaxed);}
    }
}

fn human_len(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1}MB", n as f64 / (1u64 << 20) as f64)
    } else if n >= 1 << 10 {
        format!("{}KB", n >> 10)
    } else {
        format!("{n}B")
    }
}

fn scan_dir(
    files: &'static dyn ConfigFiles,
    folder: &ConfigPath,
    prefix: &str,
    depth: u8,
    found: &mut Vec<String>,
    notes: &mut Vec<String>,
) {
    let label = if prefix.is_empty() {
        "根目录".to_string()
    } else {
        format!("{prefix}/")
    };
    let mut total = 0usize;
    let mut listed: Vec<String> = Vec::new();
    let mut first_err: Option<String> = None;
    let mut after: Option<String> = None;
    let mut subdirs: Vec<String> = Vec::new();
    for page_no in 0..8 {
        match files.list(folder, after.as_deref(), 64) {
            Ok(page) => {
                if page.is_empty() {
                    break;
                }
                after = page.last().map(|entry| entry.name.clone());
                for entry in page {
                    total += 1;
                    let rel = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    if matches!(entry.stat.kind, ConfigEntryKind::Folder) {
                        listed.push(format!("{}/", entry.name));
                        subdirs.push(rel);
                    } else {
                        listed.push(format!("{}（{}）", entry.name, human_len(entry.stat.len)));
                        if entry.name.to_ascii_lowercase().ends_with(".litematic") {
                            found.push(rel);
                        }
                    }
                }
            }
            Err(err) => {
                if page_no == 0 {
                    first_err = Some(format!("{err:?}"));
                }
                break;
            }
        }
    }
    if total == 0 {
        match first_err {
            Some(err) => notes.push(format!("{label} 列目录失败：{err}")),
            None => notes.push(format!("{label} 是空的")),
        }
    } else {
        let shown = listed.iter().take(4).cloned().collect::<Vec<_>>().join("、");
        let more = if listed.len() > 4 { " …" } else { "" };
        notes.push(format!("{label} {total} 项：{shown}{more}"));
    }
    if depth > 1 {
        for sub in subdirs {
            if let Ok(path) = ConfigPath::new(&sub) {
                scan_dir(files, &path, &sub, depth - 1, found, notes);
            }
        }
    }
}

/// 新版引擎（原生文件选择器）把导入的文件放在 `data_files()` 根目录，老版本放在
/// `schematics/` 子目录里；两处都递归扫一遍，并把原始目录内容记成诊断行。
fn list_files(host: &dyn ClientHost) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    scan_dir(host.data_files(), &ConfigPath::root(), "", SCAN_DEPTH, &mut found, &mut notes);
    found.sort();
    found.dedup();
    notes.truncate(6);
    *lock(&SCAN_NOTES) = Some(notes);
    found
}

/// 只读缓存，绝不碰磁盘：渲染回调里做 IO 会卡帧，甚至被宿主直接掐掉
fn files() -> Vec<String> {
    lock(&FILES).clone().unwrap_or_default()
}

fn set_status(text: impl Into<String>, bad: bool) {
    *lock(&STATUS) = Some((text.into(), bad));
}

/// 清掉客户端当前投影的本地虚影/落点/材料与进度缓存（卸载或完工自动卸载共用）
fn clear_local_blueprint() {
    if let Some(ui)=lock(&UI).as_mut(){ui.position_edit=false;ui.auto_place=false;}
    *lock(&REPEAT_HOLD)=None;
    clear_easy_hold();
    *lock(&LAYER_PASS)=None;
    *lock(&MODEL) = None;
    MODEL_GEN.fetch_add(1, Ordering::Relaxed);
    *lock(&ORIGIN) = None;
    *lock(&MAT_LIST) = None;
    *lock(&STEP) = 1;
    *lock(&LAST_SYNC) = None;
    *lock(&PLACED) = (None, PlacedCache::new(), PlacedScan::new());
    *lock(&AUTO_PENDING) = Vec::new();
    *lock(&VERIFY) = None;
}

/// 服务端动作通道回话（自动放置结果 / 保存完成等）
pub fn on_server_reply(reply: crate::bridge::Reply) {
    // 整栋一键搭建完成：服务端已自动卸载投影，这里清掉客户端虚影并回执
    if reply.action == 22 && !reply.bad {
        let had_spirit = lock(&SPIRIT).is_some();
        clear_local_blueprint();
        AUTO_UNLOAD_HAD_SPIRIT.store(had_spirit, Ordering::Relaxed);
        AUTO_UNLOAD_ACK.store(true, Ordering::Relaxed);
        *lock(&STATUS) = Some((reply.text, false));
        return;
    }
    // 进入灵魂出窍失败：回滚本地调整状态；成功回话不覆盖面板提示
    if reply.action == 20 && reply.bad {
        if let Some(spirit) = lock(&SPIRIT).take() {
            *lock(&ORIGIN) = Some(spirit.saved_origin);
        }
        *lock(&STATUS) = Some((reply.text, true));
        return;
    }
    if (reply.action == 20 || reply.action == 21) && !reply.bad {
        return;
    }
    *lock(&STATUS) = Some((reply.text, reply.bad));
    if reply.refresh {
        WANT_LIST.store(true, Ordering::Relaxed);
    }
    if reply.action == 1 && !reply.source.is_empty() {
        *lock(&RESTORE) = Some(RestoreInfo {
            source: reply.source.clone(),
            origin: [reply.origin_x, reply.origin_y, reply.origin_z],
            layer: reply.layer,
        });
        *lock(&WANT) = Some(reply.source);
    }
}

/// 只登记「要载入这个文件」，真正的读盘和建解析器放到 tick 里
fn request_load(name: String) {
    *lock(&PRESERVE_ORIGIN) = None;
    set_status(format!("准备载入 {name}…"), false);
    *lock(&WANT) = Some(name);
}

/// tick 里执行：读本地文件、建解析器（整个读盘过程不在输入/渲染回调里）
fn begin_load(host: &dyn ClientHost, name: &str) {
    if lock(&PARSING).is_some() {
        set_status("上一个投影还在解析，稍等", true);
        *lock(&PRESERVE_ORIGIN) = None;
        SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
        return;
    }
    // 名字就是相对 data_files() 根的路径，直接读；老列表项再补一次 `schematics/` 前缀
    let files = host.data_files();
    let mut bytes: Option<Vec<u8>> = None;
    let mut last_err = String::from("NotFound");
    for relative in [name.to_string(), format!("{DATA_DIR}/{name}")] {
        let Ok(path) = ConfigPath::new(&relative) else {
            continue;
        };
        match files.read(&path) {
            Ok(found) => {
                bytes = Some(found);
                break;
            }
            Err(err) => last_err = format!("{err:?}"),
        }
    }
    let Some(bytes) = bytes else {
        set_status(format!("读不到 {name}（{last_err}）"), true);
        SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
        return;
    };
    if bytes.is_empty() {
        set_status(format!("{name} 是空文件"), true);
        SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
        return;
    }
    if bytes.len() > (120 << 20) {
        set_status(format!("文件太大（{} MB）", bytes.len() >> 20), true);
        SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
        return;
    }
    let mut parser = match Parser::new(Arc::new(bytes)) {
        Ok(parser) => parser,
        Err(err) => {
            set_status(format!("解析失败：{err}"), true);
            *lock(&PRESERVE_ORIGIN) = None;
            SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
            return;
        }
    };
    // 预览只需要形状：限制段数，大投影也不会把内存吃穿
    parser.run_cap = RUN_CAP;
    set_status(format!("开始解析 {name}…"), false);
    *lock(&PARSING) = Some(Parsing {
        name: name.to_string(),
        parser,
        ticks: 0,
        progress: "开始…".to_string(),
    });
}

/// 方块名 → 预览颜色（0xRRGGBB）。按常见方块族给近似色，其余按名字散列成柔和色。
fn block_color(state: &str) -> u32 {
    let s = state.to_ascii_lowercase();
    let has = |word: &str| s.contains(word);
    if has("cherry_leaves") || has("pink_petals") || has("pink_wool") || has("pink_concrete")
        || has("pink_terracotta") || has("pink_glazed") || has("pink_stained")
    {
        return 0xF7A8C8;
    }
    if has("cherry_log") || has("cherry_wood") || has("cherry_planks") || has("stripped_cherry") {
        return 0xD7A68A;
    }
    if has("diamond_block") || has("blue_ice") || has("light_blue_wool") || has("light_blue_concrete")
        || has("light_blue_stained") || has("cyan_wool") || has("cyan_concrete") || has("cyan_stained")
    {
        return 0x8FE3F2;
    }
    if has("water") || has("ice") || has("blue_wool") || has("blue_concrete") || has("blue_stained") {
        return 0x6FA8F5;
    }
    if has("leaves") || has("grass_block") || has("moss") || has("mossy") || has("bamboo")
        || has("green_wool") || has("green_concrete") || has("green_stained") || has("lime_")
    {
        return 0x7CCB7A;
    }
    if has("log") || has("wood") || has("planks") || has("fence") || has("stairs") && has("oak")
        || has("spruce") || has("dark_oak") || has("acacia") || has("jungle") || has("mangrove")
    {
        return 0xB58B64;
    }
    if has("white_") || has("snow") || has("quartz") || has("diorite") || has("calcite") {
        return 0xF0F0F0;
    }
    if has("black") || has("deepslate") || has("basalt") || has("obsidian") || has("coal")
        || has("dark") || has("netherite")
    {
        return 0x4A4A58;
    }
    if has("stone") || has("cobble") || has("andesite") || has("gravel") || has("tuff") {
        return 0xA6A6A6;
    }
    if has("dirt") || has("mud") || has("soul") || has("podzol") || has("coarse") {
        return 0x8A6A4A;
    }
    if has("brick") || has("terracotta") || has("granite") || has("copper") {
        return 0xC97858;
    }
    if has("gold") || has("glowstone") || has("torch") || has("lantern") || has("shroomlight")
        || has("honey") || has("yellow")
    {
        return 0xF5D76E;
    }
    if has("red_") || has("redstone") || has("crimson") || has("nether_wart") || has("tnt") {
        return 0xE06C6C;
    }
    if has("purple") || has("amethyst") || has("magenta") || has("crying") || has("portal") {
        return 0xB18CE0;
    }
    if has("glass") {
        return 0xBFE8F5;
    }
    if has("lava") || has("fire") || has("orange") || has("shroom") {
        return 0xF29B4A;
    }
    if has("chest") || has("barrel") || has("crafting") || has("furnace") || has("smoker") {
        return 0xC49A5A;
    }
    // 其他方块：按名字稳定散列到柔和色，至少能区分相邻材料
    let mut hash: u32 = 2166136261;
    for byte in s.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16777619);
    }
    let palette = [
        0xE8B4B8, 0xD9C27A, 0xA8D8B0, 0x9BC7E8, 0xC4B0E8, 0xE8C49B, 0xB8D8D8, 0xD8B8D0,
    ];
    palette[(hash as usize) % palette.len()]
}

/// 把每层的水平段在连续层里合并成竖直柱子，减少整栋虚影的面数
fn build_boxes(layers: &[Vec<Run>]) -> Vec<GhostBox> {
    let mut boxes: Vec<GhostBox> = Vec::new();
    let mut open: HashMap<(u16, u16, u16, u16), u16> = HashMap::new();
    for (y, layer) in layers.iter().enumerate() {
        let y = y as u16;
        let mut next: HashMap<(u16, u16, u16, u16), u16> = HashMap::with_capacity(layer.len());
        for run in layer {
            let key = (run.x, run.z, run.len, run.block);
            let y0 = open.remove(&key).unwrap_or(y);
            next.insert(key, y0);
        }
        for (key, y0) in open.drain() {
            boxes.push(GhostBox {
                x: key.0,
                z: key.1,
                len: key.2,
                y0,
                y1: y,
                block: key.3,
            });
        }
        open = next;
    }
    let end = layers.len() as u16;
    for (key, y0) in open {
        boxes.push(GhostBox {
            x: key.0,
            z: key.1,
            len: key.2,
            y0,
            y1: end,
            block: key.3,
        });
    }
    boxes
}

fn state_prop<'a>(state: &'a str, key: &str) -> Option<&'a str> {
    let inner = state.split('[').nth(1)?.trim_end_matches(']');
    for pair in inner.split(',') {
        if let Some((k, v)) = pair.split_once('=')
            && k.trim() == key
        {
            return Some(v.trim());
        }
    }
    None
}

/// 方块状态 → 我们打包的贴图虚影模型键。没有对应资源时回退到纯色方块。
fn ghost_model_candidate(state: &str) -> Option<String> {
    let base = state.split('[').next().unwrap_or(state).trim();
    let base = base.strip_prefix("minecraft:").unwrap_or(base);
    if let Some(stem) = base.strip_suffix("_stairs") {
        let facing = state_prop(state, "facing").unwrap_or("north");
        let half = state_prop(state, "half").unwrap_or("bottom");
        if matches!(facing, "north" | "south" | "east" | "west")
            && matches!(half, "top" | "bottom")
        {
            // 弯角（outer/inner）按直楼梯近似，不影响整体轮廓
            return Some(format!("{stem}_stairs_{facing}_{half}"));
        }
    }
    if let Some(stem) = base.strip_suffix("_slab") {
        let kind = state_prop(state, "type").unwrap_or("bottom");
        if matches!(kind, "top" | "bottom" | "double") {
            return Some(format!("{stem}_slab_{kind}"));
        }
    }
    if let Some(stem) = base.strip_suffix("_trapdoor") {
        let open = state_prop(state, "open").unwrap_or("false") == "true";
        if open {
            let facing = state_prop(state, "facing").unwrap_or("north");
            if matches!(facing, "north" | "south" | "east" | "west") {
                return Some(format!("{stem}_trapdoor_open_{facing}"));
            }
        }
        let half = state_prop(state, "half").unwrap_or("bottom");
        let half = if half == "top" { "top" } else { "bottom" };
        return Some(format!("{stem}_trapdoor_closed_{half}"));
    }
    if base.ends_with("_fence_gate") {
        return Some(base.to_string());
    }
    if let Some(stem) = base.strip_suffix("_fence") {
        let mut mask = 0u8;
        if state_prop(state, "north") == Some("true") {
            mask |= 1;
        }
        if state_prop(state, "east") == Some("true") {
            mask |= 2;
        }
        if state_prop(state, "south") == Some("true") {
            mask |= 4;
        }
        if state_prop(state, "west") == Some("true") {
            mask |= 8;
        }
        return Some(format!("{stem}_fence_c{mask}"));
    }
    if let Some(stem) = base.strip_suffix("_wall") {
        let up = usize::from(state_prop(state, "up").unwrap_or("true") != "false");
        let level = |key: &str| match state_prop(state, key) {
            Some("low") => 1,
            Some("tall") => 2,
            _ => 0,
        };
        return Some(format!(
            "{stem}_wall_w{}{}{}{}{}",
            up,
            level("north"),
            level("south"),
            level("east"),
            level("west")
        ));
    }
    if base.ends_with("_shelf") {
        let wood = base.trim_end_matches("_shelf");
        return Some(format!("{wood}_planks"));
    }
    if base.ends_with("_wall_hanging_sign") {
        let wood = base.trim_end_matches("_wall_hanging_sign");
        let facing = state_prop(state, "facing").unwrap_or("north");
        return Some(format!("hsign_{wood}_{facing}"));
    }
    if base.ends_with("_hanging_sign") {
        let wood = base.trim_end_matches("_hanging_sign");
        return Some(format!("hsign_{wood}_top"));
    }
    if base.ends_with("_wall_sign") {
        let wood = base.trim_end_matches("_wall_sign");
        let facing = state_prop(state, "facing").unwrap_or("north");
        return Some(format!("sign_{wood}_{facing}"));
    }
    if base.ends_with("_sign") {
        let wood = base.trim_end_matches("_sign");
        return Some(format!("sign_{wood}_post"));
    }
    if base.ends_with("_wall_banner") {
        let color = base.trim_end_matches("_wall_banner");
        let facing = state_prop(state, "facing").unwrap_or("north");
        return Some(format!("banner_{color}_{facing}"));
    }
    if base.ends_with("_banner") {
        let color = base.trim_end_matches("_banner");
        return Some(format!("banner_{color}_post"));
    }
    if base.ends_with("_bed") {
        let color = base.trim_end_matches("_bed");
        return Some(format!("bed_{color}"));
    }
    if base.ends_with("_shulker_box") {
        let color = base.trim_end_matches("_shulker_box");
        let color = if color.is_empty() { "purple" } else { color };
        return Some(format!("{color}_wool"));
    }
    if base.ends_with("_chain") {
        return Some("chain_y".to_string());
    }
    if base.ends_with("_lightning_rod") {
        return Some("lightning_rod_y".to_string());
    }
    if base == "chest" || base == "trapped_chest" {
        return Some("chest_like".to_string());
    }
    if base == "decorated_pot" {
        return Some("pot_like".to_string());
    }
    if base.ends_with("_copper_golem_statue") {
        return Some("copper_statue".to_string());
    }
    if base.ends_with("_log") || base.ends_with("_stem") {
        let axis_y = !state.contains('[') || state.contains("axis=y");
        return Some(if axis_y {
            base.to_string()
        } else {
            format!("{base}_all")
        });
    }
    if let Some(rest) = base.strip_suffix("_wood") {
        return Some(format!("{rest}_log_all"));
    }
    if let Some(rest) = base.strip_suffix("_hyphae") {
        return Some(format!("{rest}_stem_all"));
    }
    Some(base.to_string())
}

// All four vanilla rails have explicit simple state models. Waterlogging
// is not part of the rail geometry, and property order is immaterial.
fn rail_model_key(state:&str)->Option<String>{
    let base=state.split('[').next()?.strip_prefix("minecraft:")?;
    if !matches!(base,"rail"|"powered_rail"|"detector_rail"|"activator_rail"){return None}
    let shape=state_prop(state,"shape").unwrap_or("north_south");
    let straight=matches!(shape,"north_south"|"east_west"|"ascending_north"|"ascending_east"|"ascending_south"|"ascending_west");
    let curve=base=="rail"&&matches!(shape,"north_east"|"north_west"|"south_east"|"south_west");
    if !straight&&!curve{return None}
    let powered=base!="rail"&&state_prop(state,"powered")==Some("true");
    Some(format!("railstate_{base}_{}_{shape}",u8::from(powered)))
}
fn rail_matrix(key:&str)->Option<[f32;12]>{
    let (_,shape)=key.strip_prefix("railstate_")?.split_once("_0_").or_else(||key.strip_prefix("railstate_")?.split_once("_1_"))?;
    // Vanilla blockstate y rotations, clockwise about the block center.
    let rot=match shape{"north_south"|"ascending_north"|"ascending_south"|"south_east"=>0,"east_west"|"ascending_east"|"ascending_west"|"south_west"=>1,"north_west"=>2,"north_east"=>3,_=>return None};
    let (x,z)=match rot{
        0=>([1.,0.,0.],[0.,1.,0.]),
        1=>([0.,-1.,1.],[1.,0.,0.]),
        2=>([-1.,0.,1.],[0.,-1.,1.]),
        _=>([0.,1.,0.],[-1.,0.,1.])
    };
    // The plane spans one full horizontal block and rises exactly one
    // block, not a rotated 16x16 plane accidentally lifted into the air.
    // Keep a small consistent offset from real rails, no horizontal shrink.
    let (slope,offset)=match shape{"ascending_north"|"ascending_east"=>(-1.,1.),"ascending_south"|"ascending_west"=>(1.,0.),_=>(0.,0.)};
    Some([x[0],0.,x[1],x[2],0.,1.,slope,offset+0.015,z[0],0.,z[1],z[2]])
}
fn redstone_model_key(state:&str)->Option<String>{
 let base=state.split('[').next()?;
 match base{
  "minecraft:lever"=>{
   let face=state_prop(state,"face").unwrap_or("floor");let facing=state_prop(state,"facing").unwrap_or("north");
   if !matches!(face,"floor"|"wall"|"ceiling")||!matches!(facing,"north"|"east"|"south"|"west"){return None}
   Some(format!("leverstate_{face}_{facing}_{}",u8::from(state_prop(state,"powered")==Some("true"))))
  }
  "minecraft:redstone_wire"=>{let mut key="wirestate_".to_owned();for d in ["north","east","south","west"]{
   key.push(match state_prop(state,d).unwrap_or("none"){"none"=>'0',"side"=>'1',"up"=>'2',_=>return None});
  }Some(key)}
  _=>None
 }
}
fn lever_matrix(key:&str)->Option<[f32;12]>{
 let mut parts=key.strip_prefix("leverstate_")?.split('_');let face=parts.next()?;let facing=parts.next()?;
 let direction=match facing{"north"=>0,"east"=>1,"south"=>2,"west"=>3,_=>return None};
 let (rx,ry)=match face{"floor"=>(0,direction),"wall"=>(1,direction),"ceiling"=>(2,(direction+2)%4),_=>return None};
 // Vanilla blockstate X then Y rotations around the block centre;
 // both lever base and handle undergo the entire transform together.
 let rotate=|mut p:[f32;3]|{for _ in 0..rx{p=[p[0],p[2],1.-p[1]];}for _ in 0..ry{p=[1.-p[2],p[1],p[0]];}p};
 let t=rotate([0.,0.,0.]);let x=rotate([1.,0.,0.]);let y=rotate([0.,1.,0.]);let z=rotate([0.,0.,1.]);
 let sc=GHOST_SHRINK;let inset=0.5*(1.-sc);
 Some([(x[0]-t[0])*sc,(y[0]-t[0])*sc,(z[0]-t[0])*sc,t[0]*sc+inset,
       (x[1]-t[1])*sc,(y[1]-t[1])*sc,(z[1]-t[1])*sc,t[1]*sc+inset,
       (x[2]-t[2])*sc,(y[2]-t[2])*sc,(z[2]-t[2])*sc,t[2]*sc+inset])
}
fn wire_power(state:&str)->u8{if state.split('[').next()!=Some("minecraft:redstone_wire"){return 255}state_prop(state,"power").and_then(|v|v.parse::<u8>().ok()).unwrap_or(0).min(15)}
fn wire_tint(power:u8,normal:u32)->u32{
 if power>15{return normal}
 let f=f32::from(power)/15.;let r=if power==0{0.3}else{f*0.6+0.4};let g=(f*f*0.7-0.5).clamp(0.,1.);let b=(f*f*0.6-0.7).clamp(0.,1.);
 (normal&0xff000000)|((r*255.)as u32)<<16|((g*255.)as u32)<<8|(b*255.)as u32
}
fn ghost_model_index(state: &str) -> Option<u16> {
    if let Some(key)=rail_model_key(state).or_else(||redstone_model_key(state)){return crate::ghost_models::GHOST_MODEL_KEYS.iter().position(|k|*k==key).map(|i|i as u16)}

    // 优先使用按完整状态生成的“原版精确模型”（形状和贴图都与原版一致）
    if let Ok(pos) = crate::ghost_exact::GHOST_EXACT.binary_search_by(|(s, _)| s.cmp(&state)) {
        let key = crate::ghost_exact::GHOST_EXACT[pos].1;
        if let Some(index) = crate::ghost_models::GHOST_MODEL_KEYS
            .iter()
            .position(|k| *k == key)
        {
            return Some(index as u16);
        }
    }
    let lookup = |key: &str| -> Option<u16> {
        crate::ghost_models::GHOST_MODEL_KEYS
            .iter()
            .position(|k| *k == key)
            .map(|index| index as u16)
    };
    let candidate = ghost_model_candidate(state)?;
    if let Some(index) = lookup(candidate.as_str()) {
        return Some(index);
    }
    // 没有专用形状/状态模型时，回退到全量原版方块生成的基础模型（含朝向/轴向变体）。
    // 这样任何投影里的漏斗、活塞、发射器、投掷器等都不会变成纯色方块。
    let base = state.split('[').next().unwrap_or(state).trim();
    let base = base.strip_prefix("minecraft:").unwrap_or(base);
    if let Some(facing) = state_prop(state, "facing")
        && let Some(index) = lookup(&format!("base_{base}_f_{facing}"))
    {
        return Some(index);
    }
    if let Some(axis) = state_prop(state, "axis")
        && let Some(index) = lookup(&format!("base_{base}_a_{axis}"))
    {
        return Some(index);
    }
    lookup(&format!("base_{base}"))
}

/// 把解析结果整理成预览模型（只关心几何，不查物品）
fn build_model(name: &str, structure: crate::litematic::Structure, simplified: bool) -> Model {
    let colors: Vec<u32> = structure.palette.iter().map(|text| block_color(text)).collect();
    let palette_models: Vec<Option<u16>> = structure
        .palette
        .iter()
        .map(|text| ghost_model_index(text))
        .collect();
    // 空中和流动形态的水/岩浆都不画虚影；只保留水源/岩浆源位置当“在这里放水”的标记
    let air: Vec<bool> = structure
        .palette
        .iter()
        .map(|text| crate::is_air_state(text) || crate::is_flowing_fluid_state(text))
        .collect();
    // 材料清单：按方块基础名合并（楼梯朝向等状态合并成同一种材料）
    let mut material_counts: HashMap<String, u64> = HashMap::new();
    for layer in &structure.layers {
        for run in layer {
            let Some(text) = structure.palette.get(run.block as usize) else {
                continue;
            };
            if crate::is_air_state(text) || crate::is_flowing_fluid_state(text) {
                continue;
            }
            let base = text.split('[').next().unwrap_or(text).trim();
            let base = base.strip_prefix("minecraft:").unwrap_or(base);
            *material_counts.entry(base.to_string()).or_insert(0) += u64::from(run.len)*if is_double_slab(text){2}else{1};
        }
    }
    let mut materials: Vec<(String, u64)> = material_counts.into_iter().collect();
    materials.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut layers: Vec<Vec<Run>> = Vec::with_capacity(structure.layers.len());
    let mut total = 0u64;
    for layer in structure.layers {
        let kept: Vec<Run> = layer
            .into_iter()
            .filter(|run| !air.get(run.block as usize).copied().unwrap_or(false))
            .collect();
        total += kept.iter().map(|run| u64::from(run.len)).sum::<u64>();
        layers.push(kept);
    }
    let boxes = build_boxes(&layers);
    let first = layers.iter().position(|layer| !layer.is_empty()).unwrap_or(0);
    let last = layers
        .iter()
        .rposition(|layer| !layer.is_empty())
        .unwrap_or(0);
    let mut box_cols: HashMap<(u16, u16), Vec<GhostBox>> = HashMap::new();
    for b in &boxes {
        for x in b.x..b.x.saturating_add(b.len) {
            box_cols.entry((x, b.z)).or_default().push(*b);
        }
    }
    Model {
        name: name.to_string(),
        size: structure.size,
        region_boxes: structure.region_boxes,
        layers,
        colors,
        boxes,
        palette_models,
        first,
        last,
        total,
        simplified,
        materials,
        palette: structure.palette,
        box_cols,
    }
}

/// 客户端手持虚影对应方块、按住右键：
/// - 服务器/单机也装了本模组：交给服务端一次补一小批（原来的 action7）；
/// - 原版服务器（没装本模组）：客户端直接发原版 use_item_on 包逐格放，
///   不再要求准星正好穿过虚影，准星指着空气也会找附近对应的虚影格放上去。
#[derive(Clone, Copy)]
struct PlaceTarget {
    world: [i32; 3],
    block: u16,
}

static VANILLA_SEQ: AtomicI32 = AtomicI32::new(1);
/// 原版服务器模式：刚发包还没等到服务器回写世界的位置，避免同一格连发
static VANILLA_PENDING: Mutex<Vec<([i32; 3], u32)>> = Mutex::new(Vec::new());
/// 每帧渲染缓存下来的相机（客户端 tick 里 host.camera() 经常取不到）
static LAST_VIEW: Mutex<Option<([f64; 3], f32, f32)>> = Mutex::new(None);

fn held_item_key(host: &dyn ClientHost) -> Option<ItemKey> {
    let player = host.local_player()?;
    let living = host.living(player.entity())?;
    let stack = living.hand_item(host, Hand::Main)?;
    if stack.count() <= 0 {
        return None;
    }
    Some(stack.item())
}

/// 调色板里哪些方块 == 当前手持物品能放出来的方块
fn palette_matches_held(host: &dyn ClientHost, model: &Model, held: ItemKey) -> Vec<bool> {
    palette_item_list(host, model)
        .iter()
        .map(|item| *item == Some(held))
        .collect()
}

/// 准星指着空气时：在视线前方附近找一颗“手持方块对应的、还没放好的虚影格”。
/// 越靠近准星射线、越近优先；服务器模式允许找远一点，原版发包模式会被原版触距限制。
fn find_ghost_near_ray(
    host: &dyn ClientHost,
    model: &Model,
    origin: [i32; 3],
    eye: [f64; 3],
    yaw_deg: f32,
    pitch_deg: f32,
    matches: &[bool],
    slice: RenderSlice,
    max_dist: f64,
    max_perp: f64,
) -> Option<PlaceTarget> {
    let eye = player_reach_eye(host, eye);
    let yaw = f64::from(yaw_deg).to_radians();
    let pitch = f64::from(pitch_deg).to_radians();
    let (sin_yaw, cos_yaw) = yaw.sin_cos();
    let (sin_pitch, cos_pitch) = pitch.sin_cos();
    let dir = [
        -sin_yaw * cos_pitch,
        -sin_pitch,
        cos_yaw * cos_pitch,
    ];
    let level = host.local_player()?.entity().level(host)?;
    let states = palette_states(host, model);
    // Check only geometrically eligible cells, best score first.
    near_ray_candidates(model, origin, eye, dir, matches, slice, max_dist, max_perp)
        .into_iter()
        .map(|(target, _)| target)
        .find(|target| {
            let Some(expected) = states.get(target.block as usize).copied().flatten() else { return false; };
            if !level.is_loaded(host, target.world) { return false; }
            let Some(actual) = level.block_state(host, target.world) else { return false; };
            !state_matches(Some(actual), Some(expected))
                && auto_cell_available(host, model, target.block, actual)
        })
}

/// A block center must lie within reach. At 4.55 blocks this inspects at
/// most 1000 positions regardless of schematic size or the scan-cache cap.
fn near_ray_candidates(
    model: &Model, origin: [i32; 3], eye: [f64; 3], dir: [f64; 3],
    matches: &[bool], slice: RenderSlice, max_dist: f64, max_perp: f64,
) -> Vec<(PlaceTarget, f64)> {
    if !eye.iter().chain(dir.iter()).all(|x| x.is_finite())
        || !(0.0..=AUTO_REACH).contains(&max_dist)
        || !max_perp.is_finite() || max_perp < 0.0
    { return Vec::new(); }
    let mut lo = [0; 3];
    let mut hi = [0; 3];
    for i in 0..3 {
        let center = eye[i] - f64::from(origin[i]) - 0.5;
        let extent = model.size[i].min(i32::from(u16::MAX));
        lo[i] = ((center - max_dist).ceil() as i32).max(0);
        hi[i] = ((center + max_dist).floor() as i32).min(extent.saturating_sub(1));
        if lo[i] > hi[i] { return Vec::new(); }
    }
    let mut candidates = Vec::new();
    for y in lo[1]..=hi[1] {
        for z in lo[2]..=hi[2] {
            for x in lo[0]..=hi[0] {
                if !slice.contains(x as usize, y as usize, z as usize) { continue; }
                let (Some(wx), Some(wy), Some(wz)) =
                    (origin[0].checked_add(x), origin[1].checked_add(y), origin[2].checked_add(z))
                else { continue; };
                let v = [
                    f64::from(wx) + 0.5 - eye[0],
                    f64::from(wy) + 0.5 - eye[1],
                    f64::from(wz) + 0.5 - eye[2],
                ];
                let along = v[0] * dir[0] + v[1] * dir[1] + v[2] * dir[2];
                let len2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
                if along < 0.1 || len2 > max_dist * max_dist { continue; }
                let perp2 = len2 - along * along;
                if perp2 > max_perp * max_perp { continue; }
                let Some(block) = ghost_block_at(model, x as u16, y as u16, z as u16) else { continue; };
                if !matches.get(block as usize).copied().unwrap_or(false) { continue; }
                candidates.push((PlaceTarget { world: [wx, wy, wz], block }, perp2 + along * 0.03));
            }
        }
    }
    // Stable Y/Z/X order for ties.
    candidates.sort_by(|a, b| a.1.total_cmp(&b.1));
    candidates
}

#[cfg(test)]
#[test]
fn near_ray_large_schematic_queries_beyond_scan_cap_and_respects_slice() {
    use crate::litematic::Structure;
    let layers = vec![(0..100).map(|z| Run { x:0, z, len:100, block:0 }).collect::<Vec<_>>(); 31];
    let model = build_model("near-ray", Structure {
        size:[100,31,100], region_boxes:None, palette:vec!["minecraft:stone".into()],
        layers, regions:1, blocks:310_000,
    }, false);
    assert_eq!(model.total, 310_000);
    let origin = [-200, -40, -300];
    let eye = [-190.5, -9.5, -290.5];
    let dir = [0.0, 0.0, 1.0];
    let top = RenderSlice::new(model.size, 1, LayerMode::Single, 30, 30);
    let got = near_ray_candidates(&model, origin, eye, dir, &[true], top, AUTO_REACH, 1.5);
    assert!(!got.is_empty());
    assert_eq!(got[0].0.world, [-191, -10, -290]);
    assert!(got.len() < 100);
    assert!(got.iter().all(|(t,_)| t.world[1] == -10 && t.block == 0));
    assert!(got.windows(2).all(|w| w[0].1 <= w[1].1));
    assert!(near_ray_candidates(&model, origin, eye, dir, &[false], top, AUTO_REACH, 1.5).is_empty());
    let below = RenderSlice::new(model.size, 1, LayerMode::Single, 0, 0);
    assert!(near_ray_candidates(&model, origin, eye, dir, &[true], below, AUTO_REACH, 1.5).is_empty());
    assert!(near_ray_candidates(&model, origin, [f64::NAN,0.,0.], dir, &[true], top, AUTO_REACH, 1.5).is_empty());
}

#[cfg(test)]
#[test]
fn near_ray_matches_reference_scoring_with_negative_origin_and_clipped_slice() {
    use crate::litematic::Structure;
    let model = build_model("near-ray-small", Structure {
        size:[12,8,12], region_boxes:None, palette:vec!["minecraft:stone".into(),"minecraft:dirt".into()],
        layers:(0..8).map(|y| (0..12).map(|z| Run{x:0,z,len:12,block: (y+z)%2}).collect()).collect(),
        regions:1,blocks:1152,
    }, false);
    let origin = [-30,-4,-21];
    let eye = [-25.3, -0.2, -18.7];
    let slice = RenderSlice::new(model.size, 0, LayerMode::Range, 2, 6);
    for dir in [[0.,0.,1.],[0.,0.,-1.],[0.,1.,0.],[0.6,0.,0.8]] {
        let got = near_ray_candidates(&model, origin, eye, dir, &[true,false], slice, AUTO_REACH, 1.5);
        let mut expected = Vec::new();
        for (x,y,z,block) in model.layers.iter().enumerate().flat_map(|(y,runs)|runs.iter().flat_map(move |r|(r.x..r.x+r.len).map(move |x|(x,y as u16,r.z,r.block)))) {
            if block != 0 || !slice.contains(x as usize,y as usize,z as usize) { continue; }
            let w = [origin[0]+i32::from(x),origin[1]+i32::from(y),origin[2]+i32::from(z)];
            let v = [f64::from(w[0])+0.5-eye[0],f64::from(w[1])+0.5-eye[1],f64::from(w[2])+0.5-eye[2]];
            let along = v[0]*dir[0]+v[1]*dir[1]+v[2]*dir[2];
            let len2 = v[0]*v[0]+v[1]*v[1]+v[2]*v[2];
            let perp2 = len2-along*along;
            if along >= 0.1 && len2 <= AUTO_REACH*AUTO_REACH && perp2 <= 1.5*1.5 {
                expected.push((w,perp2+along*0.03));
            }
        }
        expected.sort_by(|a,b| a.1.total_cmp(&b.1));
        assert_eq!(got.iter().map(|(t,s)|(t.world,*s)).collect::<Vec<_>>(),expected);
    }
}

/// 从玩家真实眼睛沿视线做体素 DDA，返回准星第一个命中的“手持方块对应的、未放置的虚影”。
/// 与渲染/高亮用的相机射线分开：第三人称相机在身后时自动放置仍按玩家真实视线算，
/// 不会先打到相机和人物之间的虚影，也不会被别的方块类型的虚影挡住。
fn raycast_ghost_for_auto(
    host: &dyn ClientHost,
    model: &Model,
    origin: [i32; 3],
    view_eye: [f64; 3],
    yaw_deg: f32,
    pitch_deg: f32,
    matches: &[bool],
    slice: RenderSlice,
    max_dist: f64,
) -> Option<PlaceTarget> {
    let yaw = f64::from(yaw_deg).to_radians();
    let pitch = f64::from(pitch_deg).to_radians();
    let (sin_yaw, cos_yaw) = yaw.sin_cos();
    let (sin_pitch, cos_pitch) = pitch.sin_cos();
    let dir = [-sin_yaw * cos_pitch, -sin_pitch, cos_yaw * cos_pitch];
    if dir.iter().all(|v| v.abs() < 1e-6) {
        return None;
    }
    let pos = player_reach_eye(host, view_eye);
    let mut bx = pos[0].floor() as i32;
    let mut by = pos[1].floor() as i32;
    let mut bz = pos[2].floor() as i32;
    let step = |d: f64| -> i32 {
        if d > 0.0 { 1 } else if d < 0.0 { -1 } else { 0 }
    };
    let (sx, sy, sz) = (step(dir[0]), step(dir[1]), step(dir[2]));
    let delta = |d: f64| -> f64 {
        if d.abs() < 1e-9 { f64::INFINITY } else { (1.0 / d).abs() }
    };
    let (tdx, tdy, tdz) = (delta(dir[0]), delta(dir[1]), delta(dir[2]));
    let first = |p: f64, cell: i32, d: f64, s: i32| -> f64 {
        if d.abs() < 1e-9 {
            f64::INFINITY
        } else if s > 0 {
            ((cell + 1) as f64 - p) / d
        } else {
            (p - cell as f64) / -d
        }
    };
    let mut tmx = first(pos[0], bx, dir[0], sx);
    let mut tmy = first(pos[1], by, dir[1], sy);
    let mut tmz = first(pos[2], bz, dir[2], sz);
    let mut t = 0.0f64;
    let world_level = host.local_player().and_then(|p| p.entity().level(host));
    let states = palette_states(host, model);
    for _ in 0..96 {
        if t > max_dist {
            break;
        }
        let lx = bx - origin[0];
        let ly = by - origin[1];
        let lz = bz - origin[2];
        if lx >= 0
            && lz >= 0
            && (lx as usize) < model.size[0] as usize
            && (lz as usize) < model.size[2] as usize
            && ly >= 0
            && (ly as usize) < model.layers.len()
            && slice.contains(lx as usize,ly as usize,lz as usize)
            && let Some(block) = ghost_block_at(model, lx as u16, ly as u16, lz as u16)
            && matches.get(block as usize).copied().unwrap_or(false)
        {
            let world = [bx, by, bz];
            let level = world_level?;
            if !level.is_loaded(host, world) { return None; }
            let expected = states.get(block as usize).copied().flatten()?;
            let actual = level.block_state(host, world)?;
            // A wrong-facing or otherwise occupied cell is a correction for the player,
            // not permission to replace it or aim through it.
            if state_matches(Some(actual), Some(expected)) {
                if tmx <= tmy && tmx <= tmz { t = tmx; tmx += tdx; bx += sx; }
                else if tmy <= tmz { t = tmy; tmy += tdy; by += sy; }
                else { t = tmz; tmz += tdz; bz += sz; }
                continue;
            }
            if !auto_cell_available(host,model,block,actual) { return None; }
            let center = [world[0] as f64 + 0.5, world[1] as f64 + 0.5, world[2] as f64 + 0.5];
            let dv = [center[0] - pos[0], center[1] - pos[1], center[2] - pos[2]];
            if dv[0] * dv[0] + dv[1] * dv[1] + dv[2] * dv[2] <= AUTO_REACH * AUTO_REACH {
                return Some(PlaceTarget { world, block });
            }
        }
        if tmx <= tmy && tmx <= tmz {
            t = tmx;
            tmx += tdx;
            bx += sx;
        } else if tmy <= tmz {
            t = tmy;
            tmy += tdy;
            by += sy;
        } else {
            t = tmz;
            tmz += tdz;
            bz += sz;
        }
        let past = bx < origin[0] && sx <= 0
            || bz < origin[2] && sz <= 0
            || by < origin[1] && sy <= 0;
        let beyond = bx >= origin[0] + model.size[0] as i32 && sx >= 0
            || bz >= origin[2] + model.size[2] as i32 && sz >= 0
            || by >= origin[1] + model.layers.len() as i32 && sy >= 0;
        if past || beyond {
            break;
        }
    }
    None
}

fn push_varint(out: &mut Vec<u8>, value: i32) {
    let mut v = value as u32;
    loop {
        if v & !0x7F == 0 {
            out.push(v as u8);
            break;
        }
        out.push(((v & 0x7F) | 0x80) as u8);
        v >>= 7;
    }
}

fn pack_block_pos(p: [i32; 3]) -> i64 {
    ((i64::from(p[0]) & 0x3FF_FFFF) << 38)
        | ((i64::from(p[2]) & 0x3FF_FFFF) << 12)
        | (i64::from(p[1]) & 0xFFF)
}

/// 右键会打开界面/触发交互的方块：自动发包放置时不能拿它当点击面，
/// 否则 use_item_on 会变成“打开箱子/工作台/炉子”，而不是把新方块贴上去。
fn support_is_interactive(id: &str) -> bool {
    let id = id.strip_prefix("minecraft:").unwrap_or(id);
    if id.contains("chest") || id.contains("shulker_box") || id.contains("barrel") {
        return true;
    }
    if id.ends_with("_door") || id.contains("trapdoor") || id.contains("fence_gate") || id.ends_with("_button") {
        return true;
    }
    if id.contains("_sign") || id.contains("_banner") || id.ends_with("_bed") {
        return true;
    }
    matches!(
        id,
        "crafting_table" | "furnace" | "blast_furnace" | "smoker" | "anvil" | "chipped_anvil"
            | "damaged_anvil" | "enchanting_table" | "brewing_stand" | "beacon" | "note_block"
            | "jukebox" | "lever" | "lectern" | "loom" | "cartography_table" | "fletching_table"
            | "grindstone" | "smithing_table" | "stonecutter" | "bell" | "composter"
            | "respawn_anchor" | "cake" | "flower_pot" | "command_block" | "chain_command_block"
            | "repeating_command_block" | "structure_block" | "jigsaw" | "trapped_chest"
            | "ender_chest" | "crafter"
    )
}

/// 只允许这些普通建筑/地形方块作为远程服发包的点击附着面（右键放方块只会放置，不会开界面）
fn support_is_safe(host: &dyn ClientHost, state: BlockState, id: &str) -> bool {
    let short = id.strip_prefix("minecraft:").unwrap_or(id);
    if matches!(short, "hopper" | "dispenser" | "dropper") {
        return true;
    }
    if host.block_states().has_block_entity(state) == Some(true) {
        return false;
    }
    if matches!(
        short,
        "stone" | "cobblestone" | "mossy_cobblestone" | "smooth_stone" | "dirt" | "grass_block"
            | "coarse_dirt" | "rooted_dirt" | "podzol" | "mycelium" | "mud" | "clay" | "sand"
            | "red_sand" | "gravel" | "sandstone" | "red_sandstone" | "andesite" | "diorite"
            | "granite" | "tuff" | "calcite" | "dripstone_block" | "deepslate" | "cobbled_deepslate"
            | "netherrack" | "soul_sand" | "soul_soil" | "basalt" | "blackstone" | "end_stone"
            | "obsidian" | "glass" | "glowstone" | "prismarine" | "bricks" | "nether_bricks"
            | "end_stone_bricks" | "quartz_block" | "ice" | "packed_ice" | "snow_block"
    ) {
        return true;
    }
    const SUFFIXES: &[&str] = &[
        "_planks", "_log", "_wood", "_stem", "_hyphae", "_leaves", "_wool", "_concrete",
        "_concrete_powder", "_terracotta", "_bricks", "_tiles", "_glass", "_slab", "_stairs",
        "_stone", "_sandstone", "_deepslate", "_basalt", "_blackstone", "_prismarine",
        "_quartz", "_copper", "_mud", "_purpur", "_netherrack",
    ];
    SUFFIXES.iter().any(|suffix| short.ends_with(suffix))
}

/// 只允许这些普通建筑/地形方块作为远程服发包的点击附着面（右键放方块只会放置，不会开界面）
/// State properties are read from the already rotated/mirrored schematic palette.
fn state_property<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let (_, props) = text.split_once('[')?;
    let props = props.strip_suffix(']')?;
    props.split(',').find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        (name.trim() == key).then(|| value.trim())
    })
}
pub(crate) fn is_double_slab(text:&str)->bool{
    text.split('[').next().is_some_and(|id|id.starts_with("minecraft:")&&id.ends_with("_slab"))
        &&state_property(text,"type")==Some("double")
        &&state_property(text,"waterlogged")!=Some("true")
}
pub(crate) fn double_slab_merge_face(wanted:&str,actual:&str)->Option<i32>{
    if !is_double_slab(wanted)||wanted.split('[').next()!=actual.split('[').next(){return None}
    match state_property(actual,"type"){Some("bottom")=>Some(1),Some("top")=>Some(0),_=>None}
}
pub(crate) fn double_slab_cost(wanted:&str,actual:&str)->u32{
    if is_double_slab(wanted)&&double_slab_merge_face(wanted,actual).is_none(){2}else{1}
}
fn auto_cell_available(host:&dyn ClientHost,model:&Model,block:u16,actual:BlockState)->bool{
    host.block_states().replaceable(actual)==Some(true)||model.palette.get(block as usize).is_some_and(|wanted|
      host.block_state_string(actual).is_some_and(|text|double_slab_merge_face(wanted,&text).is_some()))
}
fn visible_slab_face(host:&dyn ClientHost,level:mod_api::LevelRef,pos:[i32;3],eye:[f64;3],face:i32)->Option<[f32;3]>{
    let end=[pos[0] as f64+0.5,pos[1] as f64+if face==1{0.49}else{0.51},pos[2] as f64+0.5];
    let h=level.clip(host,eye,end,ClipBlock::Outline,ClipFluid::None)?;
    if h.miss||h.inside||h.world_border||h.block!=pos||face_wire(h.face)!=Some(face){return None}
    let dist2=(0..3).map(|i|(h.location[i]-eye[i]).powi(2)).sum::<f64>();
    if !dist2.is_finite()||dist2>4.35*4.35{return None}
    let cursor=std::array::from_fn(|i|(h.location[i]-pos[i]as f64).clamp(0.,1.)as f32);
    ((cursor[1]-0.5).abs()<0.02).then_some(cursor)
}
#[test]fn double_slab_merge_only_same_native_material_and_correct_face(){
    let d="minecraft:stone_slab[type=double,waterlogged=false]";
    assert_eq!(double_slab_merge_face(d,"minecraft:stone_slab[type=bottom,waterlogged=true]"),Some(1));
    assert_eq!(double_slab_merge_face(d,"minecraft:stone_slab[type=top,waterlogged=false]"),Some(0));
    assert_eq!(double_slab_merge_face(d,"minecraft:oak_slab[type=top]"),None);
    assert_eq!(double_slab_merge_face(d,d),None);
    assert_eq!(double_slab_merge_face("minecraft:stone_slab[type=top]",d),None);
    assert_eq!(double_slab_cost(d,"minecraft:air"),2);
    assert_eq!(double_slab_cost(d,"minecraft:stone_slab[type=bottom]"),1);
    assert_eq!(double_slab_cost("minecraft:stone_slab[type=bottom]","minecraft:air"),1);
}
fn cardinal_from_yaw(yaw: f32) -> Option<&'static str> {
    if !yaw.is_finite() { return None; }
    Some(match (yaw / 90.0 + 0.5).floor().rem_euclid(4.0) as u8 {
        0 => "south", 1 => "west", 2 => "north", _ => "east",
    })
}
fn opposite_cardinal(dir: &str) -> Option<&'static str> {
    match dir { "south" => Some("north"), "north" => Some("south"),
        "west" => Some("east"), "east" => Some("west"), _ => None }
}
fn face_name(face: i32) -> &'static str {
    match face { 0 => "down", 1 => "up", 2 => "north", 3 => "south", 4 => "west", 5 => "east", _ => "" }
}
fn face_wire(face: BlockFace) -> Option<i32> {
    match face { BlockFace::Down=>Some(0), BlockFace::Up=>Some(1), BlockFace::North=>Some(2),
        BlockFace::South=>Some(3), BlockFace::West=>Some(4), BlockFace::East=>Some(5), _=>None }
}
/// Restrict supported orientations to states vanilla can produce from this face and the actual yaw.
/// Compound/neighbor-driven state properties are verified after the real server response.
fn placement_cursor(text: &str, face: i32, mut cursor: [f32;3], yaw: Option<f32>) -> Option<[f32;3]> {
    let id = text.split('[').next()?.strip_prefix("minecraft:").unwrap_or("");
    if id.is_empty() { return Some(cursor); }
    if let Some(axis) = state_property(text, "axis") {
        // Pillars/logs use the axis of the clicked face.
        let axis_face = match face {0|1=>"y",2|3=>"z",4|5=>"x",_=>return None};
        if axis != axis_face {return None;}
    }
    let half = if id.ends_with("_slab") {state_property(text,"type")}
        else if id.ends_with("_stairs") {state_property(text,"half")} else {None};
    if let Some(half) = half {
        // Double slabs require a separate manual second use against the existing slab.
        if half == "double" { return None; }
        match (half,face) {
            ("top",1)|("bottom",0)=>return None,
            ("top",2..=5)=>cursor[1]=0.75,
            ("bottom",2..=5)=>cursor[1]=0.25,
            ("top",0)|("bottom",1)=>{},
            _=>return None,
        }
    }
    if let Some(facing)=state_property(text,"facing") {
        if id.ends_with("_stairs") {
            if yaw.and_then(cardinal_from_yaw)!=Some(facing){return None;}
        }else if matches!(id,"furnace"|"blast_furnace"|"smoker"|"barrel"|"loom"|"stonecutter")
            && id!="barrel" {
            if yaw.and_then(cardinal_from_yaw).and_then(opposite_cardinal)!=Some(facing){return None;}
        }else if id=="wall_torch"||id.ends_with("_wall_torch")||id.ends_with("_wall_sign")||id.ends_with("_wall_banner") {
            if face_name(face)!=facing{return None;}
        }
    }
    Some(cursor)
}

#[cfg(test)]
#[test]
fn native_placement_face_and_height_respect_schematic_state() {
    let mid=[0.5,0.5,0.5];
    assert_eq!(placement_cursor("minecraft:oak_log[axis=x]",5,mid,None),Some(mid));
    assert_eq!(placement_cursor("minecraft:oak_log[axis=x]",1,mid,None),None);
    assert_eq!(placement_cursor("minecraft:stone_slab[type=top]",3,mid,None),Some([0.5,0.75,0.5]));
    assert_eq!(placement_cursor("minecraft:stone_slab[type=bottom]",0,mid,None),None);
    assert_eq!(placement_cursor("minecraft:stone_slab[type=double]",1,mid,None),None);
    assert_eq!(placement_cursor("minecraft:oak_stairs[facing=north,half=bottom,shape=straight]",2,mid,Some(180.0)),Some([0.5,0.25,0.5]));
    assert_eq!(placement_cursor("minecraft:oak_stairs[facing=north,half=bottom]",2,mid,Some(0.0)),None);
    assert_eq!(placement_cursor("minecraft:furnace[facing=north]",3,mid,Some(0.0)),Some(mid));
    assert_eq!(placement_cursor("minecraft:wall_torch[facing=east]",4,mid,None),None);
    assert_eq!(placement_cursor("minecraft:wall_torch[facing=east]",5,mid,None),Some(mid));
}
/// 原版服务器兼容：替目标虚影格找一面能点的相邻实体方块，发 use_item_on
fn vanilla_try_place(
    host: &mut dyn ClientHost,
    model: &Model,
    target: PlaceTarget,
    eye: [f64; 3],
    tick_now: u32,
) -> bool {
    let Some(player) = host.local_player() else { return false; };
    let Some(level) = player.entity().level(host) else { return false; };
    let eye = player.entity().eye_position(host).unwrap_or(eye);
    let p = target.world;
    // 只放生存触距 4.5 格以内的格（眼睛到目标方块中心）
    let tc = [p[0] as f64 + 0.5, p[1] as f64 + 0.5, p[2] as f64 + 0.5];
    let dv = [tc[0] - eye[0], tc[1] - eye[1], tc[2] - eye[2]];
    if dv[0] * dv[0] + dv[1] * dv[1] + dv[2] * dv[2] > AUTO_REACH * AUTO_REACH {
        return false;
    }
    // 世界已经是目标状态或同种方块（箱子朝向/双箱类型等状态会随放置方向变化）：不用发
    if let Some(text) = model.palette.get(target.block as usize)
        && let Some(target_state) = host.block_state_id(text)
        && let Some(actual) = level.block_state(host, p)
    {
        if state_matches(Some(actual), Some(target_state)) {
            return false;
        }
    }
    // 目标格必须可替换（空气、草、雪层、水等）
    if !level.is_loaded(host, p) { return false; }
    let Some(cur) = level.block_state(host, p) else { return false; };
    let Some(text) = model.palette.get(target.block as usize) else { return false; };
    let merge_face=host.block_state_string(cur).and_then(|actual|double_slab_merge_face(text,&actual));
    if host.block_states().replaceable(cur) != Some(true) && merge_face.is_none() { return false; }
    if host.block_state_id(text).is_none() { return false; }
    let Some(material) = palette_item_list(host, model).get(target.block as usize).copied().flatten() else { return false; };
    if held_item_key(host) != Some(material) { return false; }
    let yaw = host.local_rotation().map(|r|r[0]);
    // 不要往玩家身体里放
    let feet_y = eye[1] - 1.62;
    let cx = p[0] as f64 + 0.5;
    let cy = p[1] as f64;
    let cz = p[2] as f64 + 0.5;
    if (cx - eye[0]).abs() < 0.42
        && (cz - eye[2]).abs() < 0.42
        && cy + 1.0 > feet_y
        && cy < feet_y + 1.85
    {
        return false;
    }
    // 去重：刚刚发过、还没回写的格先跳过
    {
        let mut pending = lock(&VANILLA_PENDING);
        pending.retain(|(_, t)| tick_now.wrapping_sub(*t) < 40);
        if pending.iter().any(|(pos, _)| *pos == p) {
            return false;
        }
    }
    // 六面：face 与贴着的面（点击位置 + 法线 = 目标格）
    // (face, normal, cursor)
    const FACES: [(i32, [i32; 3], [f32; 3]); 6] = [
        (1, [0, 1, 0], [0.5, 1.0, 0.5]),   // UP
        (0, [0, -1, 0], [0.5, 0.0, 0.5]),  // DOWN
        (2, [0, 0, -1], [0.5, 0.5, 0.0]),  // NORTH
        (3, [0, 0, 1], [0.5, 0.5, 1.0]),   // SOUTH
        (4, [-1, 0, 0], [0.0, 0.5, 0.5]),  // WEST
        (5, [1, 0, 0], [1.0, 0.5, 0.5]),   // EAST
    ];
    let mut best: Option<(i32, [i32; 3], [f32; 3])> = None;
    let mut best_dist = f64::INFINITY;
    if let Some(face)=merge_face{
        // Click only the exposed face at the middle of the existing same-material half.
        let Some(cursor)=visible_slab_face(host,level,p,eye,face)else{return false};
        best=Some((face,p,cursor));
    }else {
    let halves=if is_double_slab(text){vec![text.replace("type=double","type=bottom"),text.replace("type=double","type=top")]}else{vec![text.clone()]};
    for placement in &halves {
    for (face, normal, cursor) in FACES {
        let Some(cursor) = placement_cursor(placement, face, cursor, yaw) else { continue; };
        let q = [p[0] - normal[0], p[1] - normal[1], p[2] - normal[2]];
        if !level.is_loaded(host,q) {continue;}
        let Some(state) = level.block_state(host, q) else { continue; };
        if host.block_states().replaceable(state) != Some(false) {
            continue;
        }
        let sid = state.block().id(host);
        if support_is_interactive(&sid) {
            continue;
        }
        // 远程服兼容：只点确认“右键不会触发交互”的普通建筑方块当附着面，
        // 不再用黑名单猜——漏掉一个功能方块就会把界面打开
        if !support_is_safe(host, state, &sid) {
            continue;
        }
        // Raycast into the support by a tiny distance. Only use the actual visible
        // support face and real hit point; never send a click through another block.
        let point = std::array::from_fn::<_,3,_>(|i| q[i] as f64 + f64::from(cursor[i]) - f64::from(normal[i])*0.01);
        let Some(hit) = level.clip(host,eye,point,ClipBlock::Outline,ClipFluid::None) else {continue;};
        if hit.miss || hit.inside || hit.world_border || hit.block != q || face_wire(hit.face)!=Some(face) {continue;}
        let hit_cursor = std::array::from_fn::<_,3,_>(|i| (hit.location[i] - q[i] as f64).clamp(0.0,1.0) as f32);
        let Some(wanted) = placement_cursor(placement,face,hit_cursor,yaw) else {continue;};
        // Never start a new slab by mistakenly merging a same-material slab in the support cell.
        if placement.split('[').next().is_some_and(|v|v.ends_with("_slab"))&&sid==placement.split('[').next().unwrap_or("")
            &&host.block_state_string(state).is_some_and(|s|slab_merges(&s,true,normal,f64::from(hit_cursor[1]))){continue;}
        // If a partial support's true hit falls on the opposite half, skip it.
        if (wanted[1] > 0.5 && hit_cursor[1] <= 0.5) || (wanted[1] < 0.5 && hit_cursor[1] > 0.5) {continue;}
        let dist2 = (0..3).map(|i| (hit.location[i]-eye[i]).powi(2)).sum::<f64>();
        if dist2 > 4.35 * 4.35 || !dist2.is_finite() {continue;}
        if dist2 < best_dist { best=Some((face,q,hit_cursor));best_dist=dist2; }
    }
    }}
    let Some((face, clicked, cursor)) = best else {
        return false;
    };
    let seq = VANILLA_SEQ.fetch_add(1, Ordering::Relaxed).max(0);
    let mut body = Vec::with_capacity(40);
    push_varint(&mut body, 0); // main hand
    body.extend_from_slice(&pack_block_pos(clicked).to_be_bytes());
    push_varint(&mut body, face);
    for c in cursor {
        body.extend_from_slice(&c.to_be_bytes());
    }
    body.push(0); // inside
    body.push(0); // world border
    push_varint(&mut body, seq);
    let Ok(id) = mod_api::Identifier::parse("minecraft:use_item_on") else { return false; };
    let packet = mod_api::ServerboundPlayPacket::new(id, body);
    if host.send_packet(packet).is_ok() {
        // 远程原版服有时不回放放置音效：客户端本地补一个方块自己的放置音
        // The server's real block update/sound confirms the interaction.
        lock(&VANILLA_PENDING).push((p, tick_now));
        // 立刻把这一格记成已放，避免服务器方块回写慢时对同一格重复发包（功能方块会反复打开界面）
        if let Some(origin) = *lock(&ORIGIN) {
            let lx = p[0] - origin[0];
            let ly = p[1] - origin[1];
            let lz = p[2] - origin[2];
            if (0..=i32::from(u16::MAX)).contains(&lx)
                && (0..=i32::from(u16::MAX)).contains(&ly)
                && (0..=i32::from(u16::MAX)).contains(&lz)
            {
                lock(&AUTO_PENDING).push(((lx as u16, ly as u16, lz as u16), p, target.block, tick_now, cur));
            }
        }
        true
    } else {
        false
    }
}

// A native batch reads the actual client chunks. Keep the preparation bounded
// per tick and require a single fresh whole-layer snapshot before advancing.
// Without a block-change revision API, a multi-tick prefix alone cannot prove
// that earlier cells are still correct. Very large/incomplete layers therefore
// require manual advance rather than risking a hook timeout or false success.
const LAYER_VERIFY_BATCH:usize=128;
const LAYER_SNAPSHOT_CAP:usize=16_384;
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
struct LayerVerifyKey { generation:u32, origin:[i32;3], layer:usize }
#[derive(Clone,Copy,Default)]
struct LayerCursor { run:usize, dx:u16 }
fn layer_count(runs:&[Run],simplified:bool)->Option<usize>{
    if simplified||runs.len()>LAYER_SNAPSHOT_CAP{return None}
    runs.iter().try_fold(0usize,|n,r|{
        let n=n.checked_add(usize::from(r.len))?;
        (n<=LAYER_SNAPSHOT_CAP).then_some(n)
    })
}
impl LayerCursor {
    fn chunk(&mut self,runs:&[Run],origin:[i32;3],layer:usize,limit:usize)->Option<(Vec<[i32;3]>,Vec<u16>)>{
        let y=u16::try_from(layer).ok()?;
        let mut positions=Vec::with_capacity(limit);
        let mut blocks=Vec::with_capacity(limit);
        while positions.len()<limit {
            let Some(r)=runs.get(self.run)else{break};
            if self.dx>=r.len{self.run+=1;self.dx=0;continue}
            let x=r.x.checked_add(self.dx)?;
            positions.push(placed_world(origin,(x,y,r.z))?);
            blocks.push(r.block);
            self.dx+=1;
            if self.dx==r.len{self.run+=1;self.dx=0;}
        }
        Some((positions,blocks))
    }
}
struct LayerPass {
    key:LayerVerifyKey,count:Option<usize>,cursor:LayerCursor,
    verified:Vec<u32>,warned:bool,retry_since:Option<u32>,
}
impl LayerPass {
    fn new(key:LayerVerifyKey,runs:&[Run],simplified:bool)->Self{
        let count=layer_count(runs,simplified);
        Self{key,count,cursor:LayerCursor::default(),verified:Vec::new(),warned:false,retry_since:None}
    }
    fn restart(&mut self){self.cursor=LayerCursor::default();self.verified.clear();}
}
static LAYER_PASS:Mutex<Option<LayerPass>>=Mutex::new(None);
fn raw_snapshot_matches(actual:&[Option<u32>],verified:&[u32])->bool{
    actual.len()==verified.len()&&actual.iter().zip(verified).all(|(a,b)|*a==Some(*b))
}
fn layer_finished(host: &dyn ClientHost, model: &Model, origin: [i32; 3], layer: usize) -> bool {
    let Some(player)=host.local_player()else{return false};
    if player.entity().level(host).is_none(){return false}
    let Some(runs)=model.layers.get(layer)else{return false};
    let key=LayerVerifyKey{generation:MODEL_GEN.load(Ordering::Relaxed),origin,layer};
    let mut slot=lock(&LAYER_PASS);
    if slot.as_ref().is_none_or(|p|p.key!=key){*slot=Some(LayerPass::new(key,runs,model.simplified));}
    let pass=slot.as_mut().unwrap();
    let Some(count)=pass.count else{
        if !pass.warned {
            pass.warned=true;
            set_status("本层超过安全校验上限或蓝图已简化，请手动翻层；简易放置仍可用。",false);
        }
        return false
    };
    if count==0{return true}
    let now=TICK_NO.load(Ordering::Relaxed);
    if pass.retry_since.is_some_and(|tick|now.wrapping_sub(tick)<10){return false}
    // An unfinished or unavailable batch is retried at the previous half-second
    // cadence; successful batches can advance their bounded cursor every tick.
    pass.retry_since=Some(now);
    let mut cursor=pass.cursor;
    let limit=(count-pass.verified.len()).min(LAYER_VERIFY_BATCH);
    let Some((positions,blocks))=cursor.chunk(runs,origin,layer,limit)else{pass.restart();return false};
    if positions.len()!=limit{pass.restart();return false}
    let Some(raw)=host.client_block_states(&positions)else{return false};
    if raw.len()!=positions.len(){return false}
    let mut expected=HashMap::<u16,Option<BlockState>>::new();
    let mut actual=HashMap::<u32,Option<BlockState>>::new();
    let mut checked=Vec::with_capacity(limit);
    for (id,block) in raw.into_iter().zip(blocks) {
        let Some(id)=id else{return false};
        let target=*expected.entry(block).or_insert_with(||model.palette.get(block as usize).and_then(|text|host.block_state_id(text)));
        let found=*actual.entry(id).or_insert_with(||host.block_state_from_id(id));
        if !state_matches(found,target){return false}
        checked.push(id);
    }
    pass.cursor=cursor;
    pass.verified.extend(checked);
    pass.retry_since=None;
    if pass.verified.len()!=count{return false}
    // Small layers were checked in exactly one native snapshot. For larger
    // layers re-read ALL positions together and compare the exact numeric
    // states proven during preparation, without thousands of metadata calls.
    let complete=if count<=LAYER_VERIFY_BATCH {true}else{
        LayerCursor::default().chunk(runs,origin,layer,count)
            .filter(|(positions,_)|positions.len()==count)
            .and_then(|(positions,_)|host.client_block_states(&positions))
            .is_some_and(|raw|raw_snapshot_matches(&raw,&pass.verified))
    };
    pass.restart();
    if !complete{pass.retry_since=Some(now);}
    complete
}
#[cfg(test)]
#[test]
fn auto_layer_snapshot_is_bounded_exact_and_never_accepts_truncated_model(){
    let runs:Vec<_>=(0..128).map(|z|Run{x:0,z,len:128,block:0}).collect();
    assert_eq!(layer_count(&runs,false),Some(LAYER_SNAPSHOT_CAP));
    assert_eq!(layer_count(&runs,true),None);
    let mut huge=runs.clone();huge.push(Run{x:0,z:128,len:1,block:0});
    assert_eq!(layer_count(&huge,false),None);
    let mut cursor=LayerCursor::default();
    let origin=[-200,-40,-300];
    let mut all=Vec::new();
    for _ in 0..128 {
        let (positions,blocks)=cursor.chunk(&runs,origin,3,LAYER_VERIFY_BATCH).unwrap();
        assert_eq!(positions.len(),LAYER_VERIFY_BATCH);
        assert!(blocks.iter().all(|b|*b==0));
        all.extend(positions);
    }
    assert_eq!(all.len(),LAYER_SNAPSHOT_CAP);
    assert_eq!(all[0],[-200,-37,-300]);
    assert_eq!(all[LAYER_SNAPSHOT_CAP-1],[-73,-37,-173]);
    assert_eq!(LayerCursor::default().chunk(&runs,origin,3,LAYER_SNAPSHOT_CAP).unwrap().0,all);
    assert!(LayerCursor::default().chunk(&runs,[i32::MAX,0,0],3,2).is_none());
    let verified=vec![7;LAYER_SNAPSHOT_CAP];let mut raw=vec![Some(7);LAYER_SNAPSHOT_CAP];
    assert!(raw_snapshot_matches(&raw,&verified));
    raw[0]=Some(8);assert!(!raw_snapshot_matches(&raw,&verified)); // earlier cell changed
    raw[0]=None;assert!(!raw_snapshot_matches(&raw,&verified)); // chunk now unloaded
    raw[0]=Some(7);raw.pop();assert!(!raw_snapshot_matches(&raw,&verified)); // short host reply
    let key=LayerVerifyKey{generation:1,origin,layer:3};
    let mut pass=LayerPass::new(key,&runs,false);
    pass.verified.push(7);pass.cursor.run=1;pass.restart();
    assert!(pass.verified.is_empty()&&pass.cursor.run==0);
    assert_ne!(key,LayerVerifyKey{generation:2,..key});
    assert_ne!(key,LayerVerifyKey{origin:[0,0,0],..key});
    assert_ne!(key,LayerVerifyKey{layer:4,..key});
}

fn auto_place_tick(host: &mut dyn ClientHost) {
    // 服务器和个人存档功能一致：都允许自动放置/自动升层
    // 灵魂出窍调整位置期间不自动放方块，避免微调时误放
    if lock(&SPIRIT).is_some() {
        clear_easy_hold();return;
    }
    let ui = lock(&UI).clone().unwrap_or_default();
    if ui.position_edit || ui.screen != Screen::Closed || !ui.preview || !ui.show_blocks || !ui.auto_place || !host.playing() {
        clear_easy_hold();return;
    }
    let tick_now=TICK_NO.load(Ordering::Relaxed);
    let held=use_down(host);
    let mut press=if ui.auto_use_hold{fresh_easy_press(tick_now)}else{None};
    // Vanilla's four-tick cooldown runs even after the click is released.
    let credit_now={
        let mut cooldown=lock(&AUTO_COOLDOWN);
        *cooldown=cooldown.saturating_sub(1);
        let mut credit=lock(&AUTO_CREDIT);
        if *cooldown==0&&*credit==0{*credit=1;}
        *credit
    };
    if ui.auto_use_hold {
        // A single accepted Press survives release once; after its intent
        // is consumed the unheld mapping resets immediately. Polling alone
        // cannot arm a hold that began away from a ghost.
        let armed=*lock(&EASY_HOLD);
        match easy_gate(held,armed,press.is_some()){
            EasyGate::Reset=>{clear_easy_hold();return},
            EasyGate::Wait=>{*lock(&EASY_PRESS)=None;return},
            EasyGate::Active=>{},
        }
    }else{clear_easy_hold();}

    // 分层搭建 + 自动升层：当前层的方块全部和世界一致后，自动翻到下一层继续自动放置
    if ui.single_y() && ui.auto_layer {
        if let Some(model) = lock(&MODEL).clone()
            && let Some(origin) = current_origin(host, &model)
        {
            let layer = ui.layer.min(model.layers.len().saturating_sub(1));
            if layer + 1 < model.layers.len() && layer_finished(host, &model, origin, layer) {
                let next = (layer + 1).min(model.layers.len().saturating_sub(1));
                if next != layer
                    && let Some(ui_mut) = lock(&UI).as_mut()
                    && ui_mut.layer == layer
                {
                    let before=LayerPrefs::capture(ui_mut);
                    ui_mut.layer = next;
                    record_layer_edit(before,ui_mut);
                }
            }
        }
    }
    let ui = lock(&UI).clone().unwrap_or_default();
    if !ui.auto_use_hold {
        if credit_now == 0 { return; }
        let tick = TICK_NO.load(Ordering::Relaxed);
        let mut pending = lock(&AUTO_PENDING);
        pending.retain(|(_, _, _, sent, _)| tick.wrapping_sub(*sent) <= 20);
        if !pending.is_empty() { return; }
    }
    let Some(model) = lock(&MODEL).clone() else {
        if ui.auto_use_hold{*lock(&EASY_HOLD)=Some(false);}return;
    };
    let Some(origin) = current_origin(host, &model) else {
        if ui.auto_use_hold{*lock(&EASY_HOLD)=Some(false);}return;
    };
    let slice=ui.slice(&model);
    if let Some(p)=press {
        if !p.valid_scope(origin,MODEL_GEN.load(Ordering::Relaxed),slice,tick_now){
            *lock(&EASY_PRESS)=None;press=None;
            if !held{clear_easy_hold();return}
        }
    }
    // Original Easy Place obtains the actual material of the visible ghost;
    // the legacy gaze mode still requires a matching item in the main hand.
    let matches=if ui.auto_use_hold{vec![true;model.palette.len()]}else{
        let Some(held)=held_item_key(host)else{return};
        let matches=palette_matches_held(host,&model,held);
        if !matches.iter().any(|m|*m){return}
        matches
    };
    let view=if ui.auto_use_hold {
        if press.is_some(){strict_view(host)}else{native_use_view(host,true)}
    }else{*lock(&LAST_VIEW)};
    let Some((eye,yaw_deg,pitch_deg))=view else{return};
    let reach_eye=player_reach_eye(host,eye);
    let aimed=if let Some(p)=press {
        if press_target_available(host,&model,p,reach_eye){Some(p.target)}else{
            *lock(&EASY_PRESS)=None;return
        }
    }else{
        let target=raycast_ghost_for_auto(host,&model,origin,eye,yaw_deg,pitch_deg,&matches,slice,AUTO_REACH);
        if ui.auto_use_hold{target.filter(|t|easy_visible(host,&model,*t,reach_eye))}else{target}
    };
    // 上一次发出的放置还没被世界确认时先不再发下一格：客户端/服务器卡顿时不会在队列里
    // 积压一堆请求，等服务器恢复后一次性全放出来
    let tick_wait = TICK_NO.load(Ordering::Relaxed);
    {
        let mut pending = lock(&AUTO_PENDING);
        pending.retain(|(_, _, _, t, _)| tick_wait.wrapping_sub(*t) <= 20);
        if !pending.is_empty() {
            return;
        }
    }
    if ui.auto_use_hold {
        if credit_now==0{return}
        let Some(target)=aimed else{return};
        let Some(required)=palette_item_list(host,&model).get(target.block as usize).copied().flatten()else{return};
        if !easy_pick_ready(host,required,tick_wait){return}
    }
    if !server_here() {
        // 原版服务器：不需要服务端装模组，客户端直接发包放眼前够得着的对应虚影
        if credit_now == 0 {
            return;
        }
        let target = if ui.auto_use_hold{aimed}else{aimed.or_else(|| find_ghost_near_ray(host, &model, origin, eye, yaw_deg, pitch_deg, &matches, ui.slice(&model), AUTO_REACH, 1.5))};
        if let Some(target) = target {
            let tick_now = TICK_NO.load(Ordering::Relaxed);
            if vanilla_try_place(host, &model, target, reach_eye, tick_now) {
                *lock(&EASY_PRESS)=None;
                *lock(&AUTO_CREDIT) = 0;
                *lock(&AUTO_COOLDOWN) = placement_cooldown(false);
            }
        }
        return;
    }
    let target = if ui.auto_use_hold{aimed}else{aimed.or_else(|| find_ghost_near_ray(host, &model, origin, eye, yaw_deg, pitch_deg, &matches, ui.slice(&model), AUTO_REACH, 1.5))};
    let Some(target) = target else {
        return;
    };
    if !easy_visible(host, &model, target, reach_eye) { return; }
    let pos = target.world;
    let Some(before)=host.local_player().and_then(|p|p.entity().level(host)).and_then(|l|l.block_state(host,pos))else{return;};
    let block = target.block;
    let Some(state) = model.palette.get(block as usize).cloned() else {
        return;
    };
    // 触距只有 4.5 格，扫描半径 5 就够；速度与原版按住右键一致（每 4 tick 放 1 格）
    let tick_now = TICK_NO.load(Ordering::Relaxed);
    if credit_now==0 || lock(&AUTO_PENDING).iter().any(|(_,world,_,_,_)|*world==pos) {return;}
    let cells=vec![(pos,0)];
    let coords=format!("F|{},{},{}",pos[0],pos[1],pos[2]);
    let req = crate::bridge::Request {
        action: 7,
        origin_x: pos[0],
        origin_y: pos[1],
        origin_z: pos[2],
        target_state: state,
        replacement: coords,
        ..Default::default()
    };
    if crate::bridge::send(host, &req) {
        *lock(&EASY_PRESS)=None;
        *lock(&AUTO_CREDIT) = 0;
        *lock(&AUTO_COOLDOWN) = placement_cooldown(true);
        let mut pending = lock(&AUTO_PENDING);
        for (p, _) in &cells {
            let local = (
                (p[0] - origin[0]).clamp(0, u16::MAX as i32) as u16,
                (p[1] - origin[1]).clamp(0, u16::MAX as i32) as u16,
                (p[2] - origin[2]).clamp(0, u16::MAX as i32) as u16,
            );
            pending.push((local, *p, block, tick_now,before));
        }
    }
}

/// 把当前本地投影/落点/单层状态同步给服务端保存（重进存档可恢复）
fn sync_preview_tick(host: &mut dyn ClientHost) {
    let Some(model) = lock(&MODEL).clone() else {
        return;
    };
    let Some(origin) = *lock(&ORIGIN) else {
        return;
    };
    let ui = lock(&UI).clone().unwrap_or_default();
    if ui.position_edit{return;} // only persist confirmed final placement
    let layer = if ui.single_y() { ui.slice(&model).min as i32 } else { -1 };
    let key = (model.name.clone(), origin, layer);
    if *lock(&LAST_SYNC) == Some(key.clone()) {
        return;
    }
    let req = crate::bridge::Request {
        action: 8,
        name: key.0.clone(),
        origin_x: origin[0],
        origin_y: origin[1],
        origin_z: origin[2],
        layer,
        ..Default::default()
    };
    if crate::bridge::send(host, &req) {
        *lock(&LAST_SYNC) = Some(key);
    }
}

/// 客户端 tick：文件 IO 和解析都在这里推进（每 tick 一点，不卡帧）
/// 调整位置页面：按住 X/Y/Z 的 −/＋ 按钮超过 0.3 秒后每 4 tick 连续移动，解决长距离只能疯狂点的问题
fn placement_hold_tick(host: &mut dyn ClientHost, tick_no: u32) {
    let (screen,position_edit)=lock(&UI).as_ref().map(|u|(u.screen,u.position_edit)).unwrap_or((Screen::Closed,false));
    if !host.playing()||host.observed_screen_id().is_some()||host.mod_screen().is_some()||
       (screen!=Screen::Placement&&!position_edit&&lock(&SPIRIT).is_none()) {
        *lock(&REPEAT_HOLD) = None;
        return;
    }
    let pressed = *lock(&PRESS);
    let Some((_, target)) = pressed.filter(|(_, t)| {
        matches!(t, Target::Button(Btn::MoveX(_) | Btn::MoveY(_) | Btn::MoveZ(_))) && {let p=*lock(&CURSOR);hit_target(p[0],p[1])==Some(*t)}
    }) else {
        *lock(&REPEAT_HOLD) = None;
        return;
    };
    if position_pending(){*lock(&REPEAT_HOLD)=None;return;}
    let mut hold = lock(&REPEAT_HOLD);
    match *hold {
        Some((t, start, last)) if t == target => {
            if tick_no.saturating_sub(start) >= 25 && tick_no.saturating_sub(last) >= 4 {
                drop(hold);
                act(host, target);
                if let Some(v) = lock(&REPEAT_HOLD).as_mut() {
                    v.2 = tick_no;
                }
            }
        }
        _ => *hold = Some((target, tick_no, tick_no)),
    }
}

pub fn tick(host: &mut dyn ClientHost) {
    TICK_NO.fetch_add(1, Ordering::Relaxed);

    if !LAYOUT_LOADED.swap(true, Ordering::Relaxed) {
        load_ui_layout(host);load_view_prefs(host);
    }
    if LAYOUT_DIRTY.swap(false, Ordering::Relaxed)
        && let Some(p) = *lock(&TAB_POS)
        && let Ok(path) = ConfigPath::new(LAYOUT_FILE)
    {
        let _ = host
            .data_files()
            .write(&path, format!("tab={:.1},{:.1}\n", p[0], p[1]).as_bytes());
    }

    let tick_no = TICK_NO.load(Ordering::Relaxed);
    update_layer_scope(host);
    if tick_no%20==0{save_view_prefs(host);flush_layer_range(host);}
    // 自动卸载回执：先本地退出灵魂出窍并恢复镜头，再确认服务端清理活动投影
    if AUTO_UNLOAD_HAD_SPIRIT.swap(false, Ordering::Relaxed) {
        let _ = leave_spirit_camera(host, true);
    }
    if AUTO_UNLOAD_ACK.swap(false, Ordering::Relaxed) {
        let req = crate::bridge::Request { action: 22, ..Default::default() };
        let _ = crate::bridge::send(host, &req);
    }
    placement_hold_tick(host, tick_no);
    spirit_tick(host);
    // Consume real block acknowledgments before attempting the next cell.
    scan_placed_tick(host);
    auto_place_tick(host);
    if tick_no % 10 == 0 {
        sync_preview_tick(host);
    }
    verify_tick(host);
    client_save_tick(host);
    poll_native_import(host);
    let retry = lock(&FILES).is_none() && tick_no % 100 == 0;
    if WANT_LIST.swap(false, Ordering::Relaxed) || retry {
        let listed = list_files(host);
        let empty = listed.is_empty();
        *lock(&FILES) = Some(listed);
        let _ = empty;
        {
            let mut cached = lock(&UI);
            let ui = cached.get_or_insert_with(Ui::default);
            if ui.pick >= files().len() {
                ui.pick = 0;
            }
        }
    }

    if let Some(name) = lock(&WANT).take() {
        begin_load(host, &name);
    }

    // parser 先取出来再动：既不长时间占着锁，被掐断时也不会留下死锁
    let Some(mut parsing) = lock(&PARSING).take() else {
        return;
    };
    parsing.ticks += 1;
    let mut budget = PARSE_BUDGET;
    let done = match parsing.parser.step(&mut budget) {
        Ok(done) => done,
        Err(err) => {
            set_status(format!("解析失败：{err}"), true);
            *lock(&PRESERVE_ORIGIN) = None;
            SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
            return;
        }
    };
    parsing.progress = parsing.parser.progress();
    if !done {
        *lock(&PARSING) = Some(parsing);
        return;
    }
    let Some(structure) = parsing.parser.take() else {
        return;
    };
    let name = parsing.name.clone();
    let dropped = parsing.parser.runs_dropped;
    let (rot, mirror) = (*lock(&ROT), *lock(&MIRROR));
    let structure = crate::litematic::transform(structure, rot, mirror);
    *lock(&VERIFY) = None;
    let model = build_model(&name, structure, dropped > 0);
    let preserved_origin = lock(&PRESERVE_ORIGIN).take();
    if dropped > 0 {
        set_status("预览已简化（投影太大）", false);
    } else {
        set_status(String::new(), false);
    }
    let restored = lock(&RESTORE).take().filter(|r| r.source == name);
    let fresh=restored.is_none()&&preserved_origin.is_none();
    {
        let mut cached = lock(&UI);
        let ui = cached.get_or_insert_with(Ui::default);
        ui.preview = true;
        // The original stores its render range per dimension, not per parsed
        // schematic. Preserve it through reloading and rotation; fall back to
        // legacy server single-Y restoration only when there is no local range.
        let legacy = restored.as_ref().map(|r| r.layer).filter(|v| *v >= 0);
        let pref = lock(&LAYER_PREFS).select_for_model(model.first,legacy);
        pref.apply(ui, model.size);
        // A different schematic/range never arms automatic placement.
        ui.auto_place = false;
        clear_easy_hold();
    }
    let model = Arc::new(model);
    // 重进存档或旋转换算重载时保留落点（按底面积中心对齐）；新投影默认放在玩家身前
    *lock(&ORIGIN) = if let Some(r) = restored {
        Some(r.origin)
    } else if let Some((old_origin, old_size)) = preserved_origin {
        let mut adjusted = old_origin;
        adjusted[0] += (old_size[0] - model.size[0]) / 2;
        adjusted[2] += (old_size[2] - model.size[2]) / 2;
        Some(adjusted)
    } else {
        front_origin(host, &model)
    };
    if fresh{*lock(&STEP)=1;}
    *lock(&MODEL) = Some(model);
    MODEL_GEN.fetch_add(1, Ordering::Relaxed);
    *lock(&LAYER_PASS)=None;
    *lock(&PREVIEW_SELECT) = None;
    *lock(&PALETTE_STATES) = None;
    *lock(&PALETTE_ITEMS) = None;
    *lock(&PLACED)=(None,PlacedCache::new(),PlacedScan::new());
    lock(&VANILLA_PENDING).clear();
    *lock(&AUTO_PENDING) = Vec::new();
    *lock(&VERIFY) = None;
    // A fresh explicit load exposes position controls in the live world,
    // never the full-screen legacy placement page or free camera. Restores
    // and rotations preserve the existing UI instead of moving the player.
    if fresh && lock(&UI).as_ref().is_some_and(|ui|ui.screen==Screen::Closed){
        open_position_editor();
        if dropped==0{set_status("对准地面，点击准星中心或准星原点，再微调坐标",false);}
    }
    SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
}

// ── 落点 ──────────────────────────────────────────────────────────────

/// 身前落点（与服务端 place_origin 的“身前空地”规则一致）
fn front_origin(host: &dyn ClientHost, model: &Model) -> Option<[i32; 3]> {
    let player = host.local_player()?;
    let entity = player.entity();
    let position = entity.position(host)?;
    let base = [
        position[0].floor() as i32,
        position[1].floor() as i32,
        position[2].floor() as i32,
    ];
    let floor_y = base[1] - model.first as i32;
    let facing = entity
        .view_vector(host)
        .map(|vector| [vector[0], vector[2]])
        .filter(|flat| flat[0].abs() + flat[1].abs() > 1e-3)
        .unwrap_or([0.0, 1.0]);
    let (axis, forward) = if facing[0].abs() >= facing[1].abs() {
        (0usize, facing[0] > 0.0)
    } else {
        (2usize, facing[1] > 0.0)
    };
    let side = if axis == 0 { 2usize } else { 0usize };
    let mut origin = [0i32; 3];
    origin[1] = floor_y;
    origin[axis] = if forward {
        base[axis] + 2
    } else {
        base[axis] - model.size[axis].max(1) - 1
    };
    // 默认整栋放在身前一侧，不以玩家为中心左右摊开
    origin[side] = base[side];
    Some(origin)
}

/// 以玩家脚底为底面中心
fn center_origin(host: &dyn ClientHost, model: &Model) -> Option<[i32; 3]> {
    let position = host.local_player()?.entity().position(host)?;
    let base = [
        position[0].floor() as i32,
        position[1].floor() as i32,
        position[2].floor() as i32,
    ];
    Some([
        base[0] - model.size[0] / 2,
        base[1] - model.first as i32,
        base[2] - model.size[2] / 2,
    ])
}

/// 准星指向的方块顶面，水平方向以它为中心
fn hit_origin(hit:[i32;3],size:[i32;3],first:usize,center:bool)->Option<[i32;3]>{
    if size.iter().any(|&v|v<=0){return None}
    let dx=if center{size[0]/2}else{0};
    let dz=if center{size[2]/2}else{0};
    Some([hit[0].checked_sub(dx)?,hit[1].checked_add(1)?.checked_sub(i32::try_from(first).ok()?)?,hit[2].checked_sub(dz)?])
}
fn aim_origin_mode(host:&dyn ClientHost,model:&Model,center:bool)->Option<[i32;3]>{
    let hit=host.raycast(64.0)?;
    hit_origin([hit.block_x,hit.block_y,hit.block_z],model.size,model.first,center)
}
fn moved_origin(origin:[i32;3],delta:[i32;3],step:i32)->Option<[i32;3]>{
    Some([origin[0].checked_add(delta[0].checked_mul(step)?)?,origin[1].checked_add(delta[1].checked_mul(step)?)?,origin[2].checked_add(delta[2].checked_mul(step)?)?])
}
fn position_pending()->bool{lock(&WANT).is_some()||lock(&PARSING).is_some()}
fn open_position_editor(){
    let mut g=lock(&UI);let ui=g.get_or_insert_with(Ui::default);
    ui.position_edit=true;ui.position_advanced=false;ui.screen=Screen::Closed;ui.auto_place=false;ui.preview=true;
    drop(g);clear_easy_hold();clear_overlay_input();*lock(&REPEAT_HOLD)=None;
}
fn finish_position_editor(){
    if let Some(ui)=lock(&UI).as_mut(){ui.position_edit=false;ui.auto_place=false;}
    clear_easy_hold();clear_overlay_input();*lock(&REPEAT_HOLD)=None;*lock(&LAST_SYNC)=None;
}
fn apply_origin(model:&Model,origin:[i32;3])->bool{
    // Bound coordinates to valid world horizontal range and checked extents.
    if !valid_projection_origin(origin,model.size){set_status("投影位置超出世界范围",true);return false}
    if *lock(&ORIGIN)==Some(origin){return true}
    *lock(&ORIGIN)=Some(origin);
    if let Some(ui)=lock(&UI).as_mut(){ui.auto_place=false;}
    clear_easy_hold();*lock(&VERIFY)=None;*lock(&LAYER_PASS)=None;
    *lock(&AIM_GHOST)=None;*lock(&PREVIEW_SELECT)=None;*lock(&LAST_SYNC)=None;
    *lock(&PLACED)=(None,PlacedCache::new(),PlacedScan::new());
    lock(&VANILLA_PENDING).clear();lock(&AUTO_PENDING).clear();
    *lock(&AUTO_CREDIT)=0;
    true
}
fn valid_projection_origin(origin:[i32;3],size:[i32;3])->bool{
    (0..3).all(|i|size[i]>0&&origin[i].checked_add(size[i]-1).is_some_and(|end|i==1||(-30_000_000..=29_999_999).contains(&origin[i])&&(-30_000_000..=29_999_999).contains(&end)))
}

/// 当前落点；还没设定时用身前落点兜底并记下来
fn current_origin(host: &dyn ClientHost, model: &Model) -> Option<[i32; 3]> {
    if let Some(origin) = *lock(&ORIGIN) {
        return Some(origin);
    }
    let origin = front_origin(host, model)?;
    *lock(&ORIGIN) = Some(origin);
    Some(origin)
}

/// 灵魂出窍相机参数：与参考「灵魂出窍」模组一致的无碰撞原版创造飞行手感。
const SOUL_SPEED_MULTIPLIER: f64 = 1.5;
const SPAWN_ABOVE_EYES: f64 = 1.0;
const CREATIVE_FLYING_ACCELERATION: f64 = 0.05;
const CREATIVE_HORIZONTAL_SPEED: f64 = CREATIVE_FLYING_ACCELERATION * 0.98 / (1.0 - 0.91);
const CREATIVE_VERTICAL_SPEED: f64 = CREATIVE_FLYING_ACCELERATION * 3.0 / (1.0 - 0.60);

fn distance_sq(a: [f64; 3], b: [f64; 3]) -> f64 {
    a.into_iter().zip(b).map(|(a, b)| (a - b).powi(2)).sum()
}

/// 退出灵魂出窍：恢复进入前的相机类型（可选恢复朝向），并清掉状态。
fn leave_spirit_camera(host: &mut dyn ClientHost, restore_rotation: bool) -> Option<SpiritState> {
    let spirit = lock(&SPIRIT).take()?;
    host.set_camera_type(spirit.old_camera_type);
    if restore_rotation
        && host.local_player().is_some_and(|player| player.entity() == spirit.body)
    {
        let [yaw, pitch] = spirit.old_rotation;
        let _ = host.set_local_rotation(yaw, pitch);
    }
    Some(spirit)
}

/// 离开世界/换服时仅把相机类型还回去，不碰已失效的实体句柄。
fn release_spirit_on_level_change(host: &dyn ClientHost) {
    if let Some(spirit) = lock(&SPIRIT).take() {
        host.set_camera_type(spirit.old_camera_type);
    }
}

/// 灵魂出窍每 tick：用移动输入推进自由相机（不碰撞、不改玩家位置）。
fn spirit_tick(host: &mut dyn ClientHost) {
    if lock(&SPIRIT).is_none() {
        return;
    }
    if lock(&MODEL).is_none() {
        let _ = leave_spirit_camera(host, false);
        return;
    }
    let Some(session) = lock(&SPIRIT).as_ref().map(|spirit| {
        (
            spirit.body,
            spirit.level,
            spirit.body_position,
            spirit.current,
            spirit.input,
            spirit.sprint,
        )
    }) else {
        return;
    };
    let (body, level, body_position, current, input, sprint) = session;

    let body_valid = host.local_player().is_some_and(|player| {
        player.entity() == body && player.level(host) == Some(level)
    });
    let moved = body.position(host).is_none_or(|position| {
        !position.into_iter().all(f64::is_finite)
            || distance_sq(position, body_position) > 0.75 * 0.75
    });
    if !body_valid
        || moved
        || body.vehicle(host).is_some()
        || host.camera_entity().is_some_and(|view| view != body)
    {
        let _ = leave_spirit_camera(host, body_valid);
        return;
    }

    // 取走本 tick 输入并清零，避免松手后还继续滑行
    {
        let mut guard = lock(&SPIRIT);
        let Some(spirit) = guard.as_mut() else { return };
        spirit.input = [0.0; 3];
        spirit.sprint = false;
    }

    let [side, vertical, forward] = input.map(f64::from);
    let length = side.hypot(vertical).hypot(forward);
    let candidate = if length > f64::EPSILON && length.is_finite() {
        if let Some([yaw, _]) = body.rotation(host).filter(|r| r[0].is_finite()) {
            let (sin_yaw, cos_yaw) = f64::from(yaw).to_radians().sin_cos();
            let sprint_multiplier = if sprint { 2.0 } else { 1.0 };
            let horizontal_speed =
                CREATIVE_HORIZONTAL_SPEED * sprint_multiplier / side.hypot(forward).max(1.0);
            let step = [
                (side * cos_yaw - forward * sin_yaw) * horizontal_speed,
                vertical * CREATIVE_VERTICAL_SPEED,
                (side * sin_yaw + forward * cos_yaw) * horizontal_speed,
            ];
            let candidate = std::array::from_fn(|axis| {
                current[axis] + step[axis] * SOUL_SPEED_MULTIPLIER
            });
            if candidate.into_iter().all(f64::is_finite) {
                Some(candidate)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    let next = candidate.unwrap_or(current);
    let mut guard = lock(&SPIRIT);
    if let Some(spirit) = guard.as_mut() {
        spirit.previous = current;
        spirit.current = next;
    }
}

/// 进入调整位置：纯客户端灵魂出窍，从眼睛上方起飞，不改游戏模式、任何服务器都能用。
fn start_spirit(host: &mut dyn ClientHost) -> bool {
    let Some(model) = lock(&MODEL).clone() else {
        set_status("先加载蓝图，再调整位置", true);
        return false;
    };
    let Some(origin) = current_origin(host, &model) else {
        set_status("取不到落点，无法进入灵魂出窍", true);
        return false;
    };
    let Some(player) = host.local_player() else {
        set_status("找不到本地玩家，无法进入灵魂出窍", true);
        return false;
    };
    let body = player.entity();
    let Some(level) = player.level(host) else {
        set_status("取不到当前世界，无法进入灵魂出窍", true);
        return false;
    };
    let (Some(body_position), Some(eye), Some(rotation)) =
        (body.position(host), body.eye_position(host), body.rotation(host))
    else {
        set_status("取不到玩家位置或朝向，无法进入灵魂出窍", true);
        return false;
    };
    if !body_position.into_iter().chain(eye).all(f64::is_finite)
        || !rotation.into_iter().all(f32::is_finite)
    {
        set_status("玩家位置无效，无法进入灵魂出窍", true);
        return false;
    }
    if body.vehicle(host).is_some() || host.camera_entity().is_some_and(|view| view != body) {
        set_status("骑乘或特殊镜头状态下无法进入灵魂出窍", true);
        return false;
    }

    let spawn = [eye[0], eye[1] + SPAWN_ABOVE_EYES, eye[2]];
    let old_camera_type = host.camera_type();
    *lock(&SPIRIT) = Some(SpiritState {
        saved_origin: origin,
        body,
        level,
        body_position,
        previous: spawn,
        current: spawn,
        input: [0.0; 3],
        sprint: false,
        old_camera_type,
        old_rotation: rotation,
    });
    host.set_camera_type(CameraType::ThirdPersonBack);
    *lock(&PRESS) = None;
    set_screen(Screen::Closed);
    set_status("已进入灵魂出窍：用摇杆/WASD 平移、跳跃/潜行键上下飞、转动视角对准，调整完点「确认位置」", false);
    true
}

/// 确认 / 取消调整：退出灵魂出窍并恢复原来的镜头与朝向。
fn finish_spirit(host: &mut dyn ClientHost, confirm: bool) {
    let Some(spirit) = leave_spirit_camera(host, true) else {
        return;
    };
    if !confirm {
        *lock(&ORIGIN) = Some(spirit.saved_origin);
    }
    *lock(&LAST_SYNC) = None;
    sync_preview_tick(host);
    set_status(
        if confirm {
            "已确认投影位置；还需要调整可打开菜单点「调整位置」"
        } else {
            "已取消位置调整，落点已还原"
        },
        false,
    );
    *lock(&PRESS) = None;
}

/// 灵魂出窍期间接管移动输入：喂给自由相机，本体原地不动。
pub fn movement_input(_host: &dyn ClientHost, event: &mut MovementInputEvent) {
    if lock(&SPIRIT).is_none() {
        return;
    }
    let vertical = i32::from(event.jump) - i32::from(event.sneak);
    {
        let mut guard = lock(&SPIRIT);
        if let Some(spirit) = guard.as_mut() {
            spirit.input = [event.strafe, vertical as f32, event.forward];
            spirit.sprint = event.sprint;
        }
    }
    event.forward = 0.0;
    event.strafe = 0.0;
    event.jump = false;
    event.sneak = false;
    event.forward_key = false;
    event.backward_key = false;
    event.left_key = false;
    event.right_key = false;
    event.sprint = false;
}

/// 把镜头放到灵魂位置（每帧插值，其他相机属性沿用原版）。
pub fn camera_pose(_host: &dyn ClientHost, event: &mut CameraPoseEvent<'_>) {
    let Some((previous, current)) = lock(&SPIRIT).as_ref().map(|s| (s.previous, s.current)) else {
        return;
    };
    let partial = f64::from(event.partial.clamp(0.0, 1.0));
    *event.position = std::array::from_fn(|axis| {
        previous[axis] + (current[axis] - previous[axis]) * partial
    });
}

/// 灵魂出窍里按 F5 也不离开第三人称镜头（需要它来渲染本体/镜头位置覆盖）。
pub fn camera_type_cycle(_host: &mut dyn ClientHost, event: &mut CameraTypeCycleEvent<'_>) {
    if lock(&SPIRIT).is_some() {
        *event.next = CameraType::ThirdPersonBack;
    }
}

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum RestrictionReason{Occupied,OutsideLayer,Air,WrongMaterial}
impl RestrictionReason{
 fn label(self)->&'static str{match self{
    Self::Occupied=>"放置限制：目标格已经被占用",
    Self::OutsideLayer=>"放置限制：目标不在当前渲染层",
    Self::Air=>"放置限制：蓝图此处为空",
    Self::WrongMaterial=>"放置限制：手持材料与蓝图不符",
 }}
}
fn local_cell(pos:[i32;3], origin:[i32;3])->Option<[i32;3]>{
 Some([pos[0].checked_sub(origin[0])?,pos[1].checked_sub(origin[1])?,pos[2].checked_sub(origin[2])?])
}
fn near_regions(boxes:&[([i32;3],[i32;3])],local:[i32;3])->bool{
 boxes.iter().any(|(lo,hi)|(0..3).all(|a|i64::from(local[a])>=i64::from(lo[a])-2&&i64::from(local[a])<=i64::from(hi[a])+2))
}
fn restricted_cell<T:PartialEq>(near:bool,in_layer:bool,empty_space:bool,required:Option<T>,held:T)->Option<RestrictionReason>{
 if !near{return None}
 if !empty_space{return Some(RestrictionReason::Occupied)}
 if !in_layer{return Some(RestrictionReason::OutsideLayer)}
 match required{None=>Some(RestrictionReason::Air),Some(item)if item!=held=>Some(RestrictionReason::WrongMaterial),_=>None}
}
fn in_manual_slice(ui:&Ui,model:&Model,local:[i32;3])->bool{
 if ui.layer_mode==LayerMode::All{return true}
 let slice=ui.slice(model);let v=i64::from(local[slice.axis]);v>=slice.min as i64&&v<=slice.max as i64
}
fn restricted_palette_at(model:&Model,local:[i32;3])->Option<u16>{
 if !(0..3).all(|a|local[a]>=0&&local[a]<model.size[a]){return None}
 ghost_block_at(model,local[0]as u16,local[1]as u16,local[2]as u16)
}
// A second real click can complete an intended double slab; other occupied
// cells are not overwritten. Only the actual slab item and permitted face count.
fn slab_merges(text:&str,held_block:bool,face:[i32;3],relative_y:f64)->bool{
 if !held_block||!text.split('[').next().unwrap_or("").ends_with("_slab"){return false}
 match state_property(text,"type"){
   Some("bottom")=>face==[0,1,0]||(face[1]==0&&relative_y>0.5),
   Some("top")=>face==[0,-1,0]||(face[1]==0&&relative_y<=0.5),
   _=>false,
 }
}
fn manual_restriction(host:&dyn ClientHost,ui:&Ui,hand:Hand)->Option<RestrictionReason>{
 let model=lock(&MODEL).clone()?;
 if model.simplified{return None} // never treat truncated schematic data as air
 let boxes=model.region_boxes.as_deref()?;
 let origin=(*lock(&ORIGIN))?;
 let player=host.local_player()?;
 let living=host.living(player.entity())?;
 let held=living.hand_item(host,hand)?;
 let item=held.item();
 if held.count()<=0{return None}
 let placed_block=host.item_block(item);
 let fluid_bucket=placed_block.is_none()&&[crate::hud::resolve_key_pub(host,"minecraft:water"),crate::hud::resolve_key_pub(host,"minecraft:lava")].into_iter().flatten().any(|id|id==item);
 if placed_block.is_none()&&!fluid_bucket{return None}
 let CrosshairTarget::Block{pos,state,hit,..}=host.crosshair_target()?else{return None};
 let level=player.entity().level(host)?;
 let clicked=[pos.x,pos.y,pos.z];
 if !level.is_loaded(host,clicked){return None}
 let actual=level.block_state(host,clicked)?;
 if actual!=state{return None}
 // Do not prevent ordinary use of containers, doors, stations or other
 // known interactive blocks; sneak-place still gets the restriction.
 if !host.mapping("key.sneak").ok().flatten().is_some_and(|m|m.down)
    && (support_is_interactive(&state.block().id(host))||host.block_states().has_block_entity(state)==Some(true)){return None}
 let replaceable=host.block_states().replaceable(actual)?;
 let current_text=host.block_state_string(actual)?;
 let merged=slab_merges(&current_text,placed_block==Some(actual.block()),hit.face,hit.point[1]-f64::from(clicked[1]));
 let target=if replaceable||merged{clicked}else{
    if hit.face.iter().map(|v|v.abs()).sum::<i32>()!=1{return None}
    [clicked[0].checked_add(hit.face[0])?,clicked[1].checked_add(hit.face[1])?,clicked[2].checked_add(hit.face[2])?]
 };
 let local=local_cell(target,origin)?;
 if !near_regions(boxes,local){return None}
 if !level.is_loaded(host,target){return None}
 let state_at=level.block_state(host,target)?;
 let text=host.block_state_string(state_at)?;
 let desired=restricted_palette_at(&model,local);
 let desired_text=desired.and_then(|i|model.palette.get(i as usize));
 let merge_allowed=merged&&desired_text.is_some_and(|t|state_property(t,"type")==Some("double")&&t.split('[').next()==current_text.split('[').next());
 let vacant=host.block_states().replaceable(state_at)?||crate::is_fluid_state(&text)||merge_allowed;
 let within_layer=in_manual_slice(ui,&model,local);
 let required=desired.and_then(|i|palette_item_list(host,&model).get(i as usize).copied().flatten());
 if desired.is_some()&&required.is_none()&&within_layer&&vacant{return Some(RestrictionReason::WrongMaterial)}
 restricted_cell(true,within_layer,vacant,required,item)
}

/// 灵魂出窍期间屏蔽挖/放方块等交互，避免手滑动到世界。
pub fn interaction_triggered(host:&mut dyn ClientHost,event: &mut InteractionKeyMappingTriggeredEvent) -> Flow {
    if lock(&SPIRIT).is_some() {
        event.swing_hand = false;
        return Flow::Cancel;
    }
    // Intercept only a genuine use press aimed at a visible schematic cell.
    // When the initial press is elsewhere, let the normal vanilla use
    // proceed; do not arm just by moving the view during that hold.
    if event.key!=InteractionKey::Use{return Flow::Continue}
    let ui=lock(&UI).clone().unwrap_or_default();
    if ui.position_edit||ui.screen!=Screen::Closed||!ui.preview||!host.playing(){return Flow::Continue}
    if ui.auto_place&&ui.auto_use_hold&&ui.show_blocks {
        let held=use_down(host);
        let press=event.attempt==InteractionAttempt::Press;
        // Pixel world holds may start with Held rather than a queued Press.
        let beginning=press||(event.attempt==InteractionAttempt::Held&&held&&lock(&EASY_HOLD).is_none());
        if beginning && event.hand==Hand::Main {
            let captured=(||{
                let model=lock(&MODEL).clone()?;
                let origin=current_origin(host,&model)?;
                let (eye,yaw,pitch)=native_use_view(host,held)?;
                let slice=ui.slice(&model);
                let matches=vec![true;model.palette.len()];
                let target=raycast_ghost_for_auto(host,&model,origin,eye,yaw,pitch,&matches,slice,AUTO_REACH)
                    .filter(|t|easy_visible(host,&model,*t,eye))?;
                Some(EasyPress{target,origin,generation:MODEL_GEN.load(Ordering::Relaxed),slice,tick:TICK_NO.load(Ordering::Relaxed)})
            })();
            *lock(&EASY_HOLD)=Some(captured.is_some());
            *lock(&EASY_PICK_SENT)=None;
            *lock(&EASY_PRESS)=if press{captured}else{None};
        }
        if *lock(&EASY_HOLD)==Some(true){
            event.swing_hand=false;
            return Flow::Cancel;
        }
    }
    if ui.placement_restriction {
        if let Some(reason)=manual_restriction(host,&ui,event.hand){
            if event.attempt==InteractionAttempt::Press{let _=host.show_action_bar(Text::literal(reason.label()));}
            event.swing_hand=false;
            return Flow::Cancel;
        }
    }
    Flow::Continue
}

// ── 世界内预览 ────────────────────────────────────────────────────────

/// 每个虚影模型实例向自身中心内缩 0.8%，让相邻方块之间留出极小的缝隙：
/// 避免相邻模型共面 / 与真实方块表面共面时产生深度抖动（画面一直闪烁）。
const GHOST_SHRINK: f32 = 0.992;
// 纯色回退方块的六面向内缩，避免和模型/真实方块共面闪烁
const GHOST_QUAD_INSET: f64 = 0.04;

/// 水/岩浆虚影要原版不透明观感：水用原版 water_still 贴图 + 标准水色，岩浆用原版 lava_still。
fn ghost_tint_for_model(index: u16, normal: u32) -> u32 {
    match crate::ghost_models::GHOST_MODEL_KEYS.get(index as usize).copied() {
        Some("water") => 0xFFFFFFFF,
        Some("lava") => 0xFFFFFFFF,
        _ => normal,
    }
}

fn ghost_instance(at: [f64; 3], tint: u32, index:u16) -> ModelInstance {
    if let Some(matrix)=crate::ghost_models::GHOST_MODEL_KEYS.get(index as usize).and_then(|key|rail_matrix(key).or_else(||lever_matrix(key))){
        return ModelInstance::new(at,matrix,tint,LightCoords::FULL_BRIGHT,Overlay::NONE)
    }

    let s = GHOST_SHRINK;
    let t = 0.5 * (1.0 - s);
    ModelInstance::new(
        at,
        [s, 0.0, 0.0, t, 0.0, s, 0.0, t, 0.0, 0.0, s, t],
        tint,
        LightCoords::FULL_BRIGHT,
        Overlay::NONE,
    )
}

/// 超大型投影虚影：按离相机最近的方块动态填满 TEXTURED_CAP 预算
fn ensure_preview_selection(model: &Model, origin: [i32; 3], camera: [f64; 3], layer: RenderSlice) {
    let model_gen = MODEL_GEN.load(Ordering::Relaxed);
    let cam_cell = [
        (camera[0] / PREVIEW_SELECT_CELL).floor() as i32,
        (camera[1] / PREVIEW_SELECT_CELL).floor() as i32,
        (camera[2] / PREVIEW_SELECT_CELL).floor() as i32,
    ];
    let mut guard = lock(&PREVIEW_SELECT);
    if let Some(sel) = guard.as_ref()
        && sel.model_gen == model_gen
        && sel.origin == origin
        && sel.layer == layer
        && (sel.complete || sel.cam_cell == cam_cell)
    {
        *lock(&PREVIEW_STAT) = (sel.shown, sel.available);
        return;
    }
    let sel = compute_preview_selection(model, origin, camera, layer, model_gen, cam_cell);
    *lock(&PREVIEW_STAT) = (sel.shown, sel.available);
    *guard = Some(sel);
}

fn compute_preview_selection(
    model: &Model,
    origin: [i32; 3],
    camera: [f64; 3],
    layer: RenderSlice,
    model_gen: u32,
    cam_cell: [i32; 3],
) -> PreviewSelect {
    // 收集所有带贴图虚影的段；超过预算时按「段到相机的最近距离」排序，优先选离相机的方块
    let mut runs: Vec<(f32, u32, u32)> = Vec::new();
    let mut available: u64 = 0;
    for (yi, layer_runs) in model.layers.iter().enumerate() {
        let by0 = origin[1] as f64 + yi as f64;
        let by1 = by0 + 1.0;
        for (ri, run) in layer_runs.iter().enumerate() {
            if model
                .palette_models
                .get(run.block as usize)
                .copied()
                .flatten()
                .is_none()
            {
                continue;
            }
            let Some((lo,hi))=layer.allowed_run(run.x,yi,run.z,run.len) else {continue};
            available += (hi-lo) as u64;
            let bx0 = origin[0] as f64 + f64::from(run.x) + f64::from(lo);
            let bx1 = bx0 + f64::from(hi-lo);
            let bz0 = origin[2] as f64 + f64::from(run.z);
            let bz1 = bz0 + 1.0;
            let dx = if camera[0] < bx0 {
                bx0 - camera[0]
            } else if camera[0] > bx1 {
                camera[0] - bx1
            } else {
                0.0
            };
            let dy = if camera[1] < by0 {
                by0 - camera[1]
            } else if camera[1] > by1 {
                camera[1] - by1
            } else {
                0.0
            };
            let dz = if camera[2] < bz0 {
                bz0 - camera[2]
            } else if camera[2] > bz1 {
                camera[2] - bz1
            } else {
                0.0
            };
            let d2 = (dx * dx + dy * dy + dz * dz) as f32;
            runs.push((d2, yi as u32, ri as u32));
        }
    }
    let complete = available <= TEXTURED_CAP as u64;
    if !complete {
        runs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    }
    let mut grouped: BTreeMap<u16, Vec<(u16, u16, u16,u8)>> = BTreeMap::new();
    let mut shown = 0usize;
    'outer: for (_, yi, ri) in runs {
        let yi = yi as usize;
        let ri = ri as usize;
        let Some(run) = model.layers.get(yi).and_then(|layer_runs| layer_runs.get(ri)) else {
            continue;
        };
        let Some(Some(index)) = model.palette_models.get(run.block as usize).copied() else {
            continue;
        };
        let bucket = grouped.entry(index).or_default();
        let power=model.palette.get(run.block as usize).map_or(255,|state|wire_power(state));
        let Some((lo,hi))=layer.allowed_run(run.x,yi,run.z,run.len) else {continue};
        let len=hi-lo;
        let cam_dx = (camera[0] - (origin[0] as f64 + f64::from(run.x))).floor() as i32;
        let center = cam_dx.clamp(lo, hi - 1);
        let mut left = center;
        let mut right = center + 1;
        let mut emitted = 0i32;
        let mut take_left = true;
        while emitted < len {
            let dx = if take_left && left >= lo {
                let v = left;
                left -= 1;
                Some(v)
            } else if right < hi {
                let v = right;
                right += 1;
                Some(v)
            } else if left >= lo {
                let v = left;
                left -= 1;
                Some(v)
            } else {
                None
            };
            take_left = !take_left;
            let Some(dx) = dx else { break };
            emitted += 1;
            bucket.push((run.x + dx as u16, yi as u16, run.z,power));
            shown += 1;
            if shown >= TEXTURED_CAP {
                break 'outer;
            }
        }
    }
    PreviewSelect {
        model_gen,
        origin,
        layer,
        cam_cell,
        groups: grouped.into_iter().collect(),
        shown,
        available,
        complete,
    }
}

pub fn submit(host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
    let ui = lock(&UI).clone().unwrap_or_default();
    // 保存建筑界面：在世界里画出精确 XYZ 选区边框（即使当前没加载投影也显示）
    if ui.screen == Screen::Save {
        let mn = ui.save_min;
        let mx = ui.save_max;
        if mn[0] <= mx[0] && mn[1] <= mx[1] && mn[2] <= mx[2] {
            let (x0, y0, z0) = (mn[0] as f64, mn[1] as f64, mn[2] as f64);
            let (x1, y1, z1) = (mx[0] as f64 + 1.0, mx[1] as f64 + 1.0, mx[2] as f64 + 1.0);
            let col = 0xFFFFD23C;
            let mut lines: Vec<WorldLine> = Vec::new();
            for (a, b) in [
                ([x0, y0, z0], [x1, y0, z0]),
                ([x1, y0, z0], [x1, y0, z1]),
                ([x1, y0, z1], [x0, y0, z1]),
                ([x0, y0, z1], [x0, y0, z0]),
                ([x0, y1, z0], [x1, y1, z0]),
                ([x1, y1, z0], [x1, y1, z1]),
                ([x1, y1, z1], [x0, y1, z1]),
                ([x0, y1, z1], [x0, y1, z0]),
                ([x0, y0, z0], [x0, y1, z0]),
                ([x1, y0, z0], [x1, y1, z0]),
                ([x1, y0, z1], [x1, y1, z1]),
                ([x0, y0, z1], [x0, y1, z1]),
            ] {
                lines.push(WorldLine::new(a, b, col, 2.0, WorldDepth::ThroughWalls));
            }
            // 底面中线用青色，便于分辨上下
            let mid = 0xFF50C8FF;
            for (a, b) in [
                ([x0, y0, z0], [x1, y0, z0]),
                ([x1, y0, z0], [x1, y0, z1]),
                ([x1, y0, z1], [x0, y0, z1]),
                ([x0, y0, z1], [x0, y0, z0]),
            ] {
                lines.push(WorldLine::new(a, b, mid, 1.5, WorldDepth::ThroughWalls));
            }
            // 已确认的点各画一个小框，移动位置后回来还能认出选的是哪几个方块
            let marks = [(ui.save_p1, 0xFFFFD23C), (ui.save_p2, 0xFF50C8FF), (ui.save_p3, 0xFF6BE58C)];
            for (idx, (point, col)) in marks.iter().enumerate() {
                let Some(p) = point else { continue };
                let (px, py, pz) = (p[0] as f64, p[1] as f64, p[2] as f64);
                let (qx, qy, qz) = (px + 1.0, py + 1.0, pz + 1.0);
                let w = 2.5 - idx as f32 * 0.4;
                for (a, b) in [
                    ([px, py, pz], [qx, py, pz]),
                    ([qx, py, pz], [qx, py, qz]),
                    ([qx, py, qz], [px, py, qz]),
                    ([px, py, qz], [px, py, pz]),
                    ([px, qy, pz], [qx, qy, pz]),
                    ([qx, qy, pz], [qx, qy, qz]),
                    ([qx, qy, qz], [px, qy, qz]),
                    ([px, qy, qz], [px, qy, pz]),
                    ([px, py, pz], [px, qy, pz]),
                    ([qx, py, pz], [qx, qy, pz]),
                    ([qx, py, qz], [qx, qy, qz]),
                    ([px, py, qz], [px, qy, qz]),
                ] {
                    lines.push(WorldLine::new(a, b, *col, w, WorldDepth::ThroughWalls));
                }
            }
            let _ = event.draw.lines(&lines);
        }
    }
    let model = lock(&MODEL).clone();
    let Some(model) = model else {
        return;
    };
    if !ui.preview || model.total == 0 {
        return;
    }
    let Some(origin) = current_origin(host, &model) else {
        return;
    };

    let mut quads: Vec<WorldQuad> = Vec::new();
    let ghost_refs = lock(&GHOST_REFS).clone();
    let depth = WorldDepth::Tested;
    let alpha = match ui.alpha_slot {
        0 => 0x73u32,
        2 => 0xD1u32,
        _ => 0xA6u32,
    };
    // 略压一点白，让浅色贴图在半透明时也能看清纹理
    let tint = (alpha << 24) | 0x00E8E8E8;
    let camera = event.view.camera;
    let slice = ui.slice(&model);
    let placed_guard = lock(&PLACED);
    let placed_same = placed_guard.0.as_ref() == Some(&placed_key(&model, origin));
    let hidden = |lx: u16, ly: u16, lz: u16| -> bool {
        placed_same && placed_guard.1.contains(&(lx, ly, lz))
    };

    let has_model = |block: u16| -> bool {
        model
            .palette_models
            .get(block as usize)
            .copied()
            .flatten()
            .and_then(|index| ghost_refs.get(index as usize).copied().flatten())
            .is_some()
    };

    // 有原版贴图的方块：引擎每帧实例上限 16384，小投影全部显示；超大型投影按离相机最近
    // 动态选满 15500 格（不再全图隔格抽稀，移动视角后自动换到新区域），组顺序保持稳定不闪烁。
    if ui.show_blocks||ui.position_edit{
    ensure_preview_selection(&model, origin, camera, slice);
    {
        let select_guard = lock(&PREVIEW_SELECT);
        if let Some(sel) = select_guard.as_ref() {
            for (index, cells) in &sel.groups {
                let Some(model_ref) = ghost_refs.get(*index as usize).copied().flatten() else {
                    continue;
                };
                let mut instances: Vec<ModelInstance> = Vec::with_capacity(cells.len());
                for &(x, y, z,power) in cells {
                    if hidden(x, y, z) {
                        continue;
                    }
                    let at = [
                        origin[0] as f64 + f64::from(x),
                        origin[1] as f64 + f64::from(y),
                        origin[2] as f64 + f64::from(z),
                    ];
                    instances.push(ghost_instance(at, wire_tint(power,ghost_tint_for_model(*index, tint)),*index));
                }
                if !instances.is_empty() {
                    let _ = event.draw.draw_model_instances(model_ref, &instances);
                }
            }
        }
    }

    // 没打包贴图的方块：继续用彩色半透明方块近似
    // Clip merged fallback geometry before applying the existing per-frame budget.
    // Keep whole-building sampling and stop the clipped pass at the quad cap;
    // do not add another full-model scan on every frame.
    let step=if ui.layer_mode==LayerMode::All{model.boxes.len().div_ceil((MAX_QUADS/3).max(1)).max(1)}else{1};
    'fallback: for (index,ghost) in model.boxes.iter().filter(|b|!has_model(b.block)).filter_map(|b|slice.clip_box(b)).enumerate() {
        if index%step!=0{continue}
        let rgb=model.colors.get(ghost.block as usize).copied().unwrap_or(0x80D8FF);
        for dx in 0..ghost.len {
            for ly in ghost.y0..ghost.y1 {
                if quads.len()+3>MAX_QUADS{break 'fallback}
                if !hidden(ghost.x+dx,ly,ghost.z){
                    let cell=GhostBox{x:ghost.x+dx,z:ghost.z,len:1,y0:ly,y1:ly+1,block:ghost.block};
                    push_box(&mut quads,&cell,origin,camera,rgb,alpha,depth);
                }
            }
        }
    }

    }else{*lock(&PREVIEW_STAT)=(0,0);}
    if !quads.is_empty() {let _=event.draw.quads(&quads);}
    // Independent bounded marker budget; full ghost geometry cannot starve errors.
    if ui.show_verifier && let Some(v) = lock(&VERIFY).as_ref() {
        if origin==v.origin {
            let mut highlights=Vec::new();
            for (pos,kind) in v.results.markers(v.filter,origin,camera,slice) {
                let (rgb,overlay_alpha)=verifier_color(kind,ui.original_colors);
                let b=GhostBox{x:pos[0],z:pos[2],len:1,y0:pos[1],y1:pos[1]+1,block:0};
                push_box(&mut highlights,&b,origin,camera,rgb,overlay_alpha,WorldDepth::ThroughWalls);
            }
            if !highlights.is_empty(){let _=event.draw.quads(&highlights);}
        }
    }

    if !ui.show_outline&&!ui.position_edit{return}
    // 整栋包围盒 + 当前层外框，方便判断落点对不对
    let mut lines: Vec<WorldLine> = Vec::new();
    let (x0, z0) = (origin[0] as f64, origin[2] as f64);
    let (x1, z1) = (x0 + model.size[0] as f64, z0 + model.size[2] as f64);
    let y_bottom = origin[1] as f64 + model.first as f64;
    let y_top = origin[1] as f64 + model.last as f64 + 1.0;
    let far_box = 0x6050C8FF;
    for (a, b) in [
        ([x0, y_bottom, z0], [x1, y_bottom, z0]),
        ([x1, y_bottom, z0], [x1, y_bottom, z1]),
        ([x1, y_bottom, z1], [x0, y_bottom, z1]),
        ([x0, y_bottom, z1], [x0, y_bottom, z0]),
        ([x0, y_top, z0], [x1, y_top, z0]),
        ([x1, y_top, z0], [x1, y_top, z1]),
        ([x1, y_top, z1], [x0, y_top, z1]),
        ([x0, y_top, z1], [x0, y_top, z0]),
        ([x0, y_bottom, z0], [x0, y_top, z0]),
        ([x1, y_bottom, z0], [x1, y_top, z0]),
        ([x1, y_bottom, z1], [x1, y_top, z1]),
        ([x0, y_bottom, z1], [x0, y_top, z1]),
    ] {
        lines.push(WorldLine::new(a, b, far_box, 1.0, depth));
    }
    if ui.layer_mode!=LayerMode::All{
        let axis=slice.axis;let u=(axis+1)%3;let v=(axis+2)%3;
        let lo=origin.map(f64::from);
        let hi=std::array::from_fn::<_,3,_>(|i|lo[i]+model.size[i] as f64);
        for bound in [slice.min,slice.max+1] {
            let coords=[(lo[u],lo[v]),(hi[u],lo[v]),(hi[u],hi[v]),(lo[u],hi[v])];
            for i in 0..4 {
                let point=|j:usize|{let mut p=lo;p[axis]=lo[axis]+bound as f64;p[u]=coords[j].0;p[v]=coords[j].1;p};
                lines.push(WorldLine::new(point(i),point((i+1)%4),0xC0FFFFFF,1.5,depth));
            }
        }
    }
    // 准星指着的虚影格：亮黄色描边，方便对照放置
    if let Some(([ax, ay, az], _)) = *lock(&AIM_GHOST)
        && [ax,ay,az].iter().zip(origin).all(|(&a,o)|a>=o)
        && slice.contains((ax-origin[0]) as usize,(ay-origin[1]) as usize,(az-origin[2]) as usize) {
        let (hx0, hy0, hz0) = (ax as f64, ay as f64, az as f64);
        let (hx1, hy1, hz1) = (hx0 + 1.0, hy0 + 1.0, hz0 + 1.0);
        let hi = 0xFFFFD23C;
        for (a, b) in [
            ([hx0, hy0, hz0], [hx1, hy0, hz0]),
            ([hx1, hy0, hz0], [hx1, hy0, hz1]),
            ([hx1, hy0, hz1], [hx0, hy0, hz1]),
            ([hx0, hy0, hz1], [hx0, hy0, hz0]),
            ([hx0, hy1, hz0], [hx1, hy1, hz0]),
            ([hx1, hy1, hz0], [hx1, hy1, hz1]),
            ([hx1, hy1, hz1], [hx0, hy1, hz1]),
            ([hx0, hy1, hz1], [hx0, hy1, hz0]),
            ([hx0, hy0, hz0], [hx0, hy1, hz0]),
            ([hx1, hy0, hz0], [hx1, hy1, hz0]),
            ([hx1, hy0, hz1], [hx1, hy1, hz1]),
            ([hx0, hy0, hz1], [hx0, hy1, hz1]),
        ] {
            lines.push(WorldLine::new(a, b, hi, 2.5, WorldDepth::ThroughWalls));
        }
    }
    let _ = event.draw.lines(&lines);
}

fn push_box(
    out: &mut Vec<WorldQuad>,
    b: &GhostBox,
    origin: [i32; 3],
    cam: [f64; 3],
    rgb: u32,
    alpha: u32,
    depth: WorldDepth,
) {
    if out.len() + 3 > MAX_QUADS {
        return;
    }
    let inset = GHOST_QUAD_INSET;
    let x0 = origin[0] as f64 + f64::from(b.x) + inset;
    let x1 = origin[0] as f64 + f64::from(b.x + b.len) - inset;
    let z0 = origin[2] as f64 + f64::from(b.z) + inset;
    let z1 = origin[2] as f64 + f64::from(b.z) + 1.0 - inset;
    let y0 = origin[1] as f64 + f64::from(b.y0) + inset;
    let y1 = origin[1] as f64 + f64::from(b.y1) - inset;
    let color = (alpha << 24) | (rgb & 0x00FF_FFFF);

    // 水平面：相机在上方画顶面，下方画底面
    let hy = if cam[1] >= (y0 + y1) * 0.5 { y1 } else { y0 };
    out.push(WorldQuad::new(
        [
            [x0, hy, z0],
            [x0, hy, z1],
            [x1, hy, z1],
            [x1, hy, z0],
        ],
        color,
        depth,
    ));

    // 朝向相机的 X 侧面
    if cam[0] < x0 {
        out.push(WorldQuad::new(
            [
                [x0, y0, z1],
                [x0, y0, z0],
                [x0, y1, z0],
                [x0, y1, z1],
            ],
            color,
            depth,
        ));
    } else if cam[0] > x1 {
        out.push(WorldQuad::new(
            [
                [x1, y0, z1],
                [x1, y0, z0],
                [x1, y1, z0],
                [x1, y1, z1],
            ],
            color,
            depth,
        ));
    }

    // 朝向相机的 Z 侧面
    if cam[2] < z0 {
        out.push(WorldQuad::new(
            [
                [x0, y0, z0],
                [x1, y0, z0],
                [x1, y1, z0],
                [x0, y1, z0],
            ],
            color,
            depth,
        ));
    } else if cam[2] > z1 {
        out.push(WorldQuad::new(
            [
                [x0, y0, z1],
                [x1, y0, z1],
                [x1, y1, z1],
                [x0, y1, z1],
            ],
            color,
            depth,
        ));
    }
}

/// 单层预览：每个压缩段画成有颜色的半透明长方体
fn push_run(
    out: &mut Vec<WorldQuad>,
    run: &Run,
    origin: [i32; 3],
    y_top: f64,
    rgb: u32,
    alpha: u32,
    depth: WorldDepth,
) {
    if out.len() + 5 > MAX_QUADS {
        return;
    }
    let color = (alpha << 24) | (rgb & 0x00FF_FFFF);
    let inset = GHOST_QUAD_INSET;
    let y_bottom = y_top - 1.0 + inset;
    let y_top = y_top - inset;
    let x0 = origin[0] as f64 + f64::from(run.x) + inset;
    let z0 = origin[2] as f64 + f64::from(run.z) + inset;
    let x1 = origin[0] as f64 + f64::from(run.x + run.len) - inset;
    let z1 = origin[2] as f64 + f64::from(run.z) + 1.0 - inset;
    out.push(WorldQuad::new(
        [
            [x0, y_top, z0],
            [x0, y_top, z1],
            [x1, y_top, z1],
            [x1, y_top, z0],
        ],
        color,
        depth,
    ));
    out.push(WorldQuad::new(
        [
            [x0, y_bottom, z0],
            [x1, y_bottom, z0],
            [x1, y_top, z0],
            [x0, y_top, z0],
        ],
        color,
        depth,
    ));
    out.push(WorldQuad::new(
        [
            [x0, y_bottom, z1],
            [x1, y_bottom, z1],
            [x1, y_top, z1],
            [x0, y_top, z1],
        ],
        color,
        depth,
    ));
    out.push(WorldQuad::new(
        [
            [x0, y_bottom, z1],
            [x0, y_bottom, z0],
            [x0, y_top, z0],
            [x0, y_top, z1],
        ],
        color,
        depth,
    ));
    out.push(WorldQuad::new(
        [
            [x1, y_bottom, z1],
            [x1, y_bottom, z0],
            [x1, y_top, z0],
            [x1, y_top, z1],
        ],
        color,
        depth,
    ));
}

// ── 屏幕面板 ──────────────────────────────────────────────────────────

pub fn register_layer(event: &mut RegisterGuiLayersEvent<'_>) {
    event.layers.push(GuiLayer {
        id: LAYER_ID.to_string(),
        placement: GuiLayerPlacement::AboveAll,
    });
}

/// 投影菜单/按钮改在 gui_render_post 里画：F1 隐藏原版 HUD 和屏幕触屏按键时，
/// 蓝图菜单仍然保留（在菜单里按 F1 就能只把碍事的屏幕按键藏起来）。
pub fn gui_render_post(host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
    let ui = lock(&UI).clone().unwrap_or_default();
    // A fake HUD screen must not intercept the real world map, inventory,
    // native picker or another mod's screen.
    if host.mod_screen().is_some()||host.observed_screen_id().is_some()||!host.playing(){
        clear_overlay_input();return
    }
    // 视图缓存与准星虚影每 tick 都要刷新，不能因为 F1 隐藏 HUD 或打开背包就停止更新，
    // 否则自动放置会拿着过期的视线乱放。
    update_view_cache(host);
    refresh_aim_tick(host, &ui);
    if ui.screen == Screen::Closed {
        // 游戏进行中按 F1：只收起左上角「投影」按钮和识别条的绘制，不影响自动放置瞄准
        if event.gui_hidden {
            *lock(&RECT) = [0.0; 4];
            *lock(&HITS) = Vec::new();
            return;
        }
        // 打开了原版界面（背包/聊天等）时不把悬浮按钮盖在上面
        if host.observed_screen_id().is_some() {
            *lock(&RECT) = [0.0; 4];
            *lock(&HITS) = Vec::new();
            return;
        }
    }
    draw(host, event.batch);
}

/// 缓存本帧相机位置与朝向（客户端 tick 里取不到相机，只能在渲染回调里取）
fn update_view_cache(host: &dyn ClientHost) {
    if let Some(cam) = host.camera() {
        *lock(&LAST_VIEW) = Some((cam.position, cam.yaw, cam.pitch));
    }
}

/// 每客户端 tick 只重算一次准星指向的虚影（高亮/识别条用）
fn refresh_aim_tick(host: &dyn ClientHost, ui: &Ui) {
    let tick_now = TICK_NO.load(Ordering::Relaxed);
    if *lock(&AIM_TICK) == tick_now {
        return;
    }
    *lock(&AIM_TICK) = tick_now;
    let aim_now = lock(&MODEL).clone().and_then(|model| {
        if !ui.preview {
            return None;
        }
        let origin = current_origin(host, &model)?;
        aim_ghost(host, &model, origin, ui)
    });
    *lock(&AIM_GHOST) = aim_now;
}

/// 某格是否有虚影方块（忽略空气）
fn ghost_block_at(model: &Model, lx: u16, ly: u16, lz: u16) -> Option<u16> {
    let list = model.box_cols.get(&(lx, lz))?;
    for b in list {
        if ly >= b.y0 && ly < b.y1 {
            return Some(b.block);
        }
    }
    None
}

/// 从相机沿视线走格子（体素 DDA），返回准星第一个碰到的虚影方块
fn aim_ghost(
    host: &dyn ClientHost,
    model: &Model,
    origin: [i32; 3],
    ui: &Ui,
) -> Option<([i32; 3], u16)> {
    if !ui.preview || model.total == 0 {
        return None;
    }
    let camera = host.camera()?;
    let yaw = f64::from(camera.yaw).to_radians();
    let pitch = f64::from(camera.pitch).to_radians();
    let (sin_yaw, cos_yaw) = yaw.sin_cos();
    let (sin_pitch, cos_pitch) = pitch.sin_cos();
    let dir = [
        -sin_yaw * cos_pitch,
        -sin_pitch,
        cos_yaw * cos_pitch,
    ];
    if dir.iter().all(|v| v.abs() < 1e-6) {
        return None;
    }
    let pos = camera.position;
    let mut bx = pos[0].floor() as i32;
    let mut by = pos[1].floor() as i32;
    let mut bz = pos[2].floor() as i32;
    let step = |d: f64| -> i32 {
        if d > 0.0 {
            1
        } else if d < 0.0 {
            -1
        } else {
            0
        }
    };
    let (sx, sy, sz) = (step(dir[0]), step(dir[1]), step(dir[2]));
    let delta = |d: f64| -> f64 {
        if d.abs() < 1e-9 {
            f64::INFINITY
        } else {
            (1.0 / d).abs()
        }
    };
    let (tdx, tdy, tdz) = (delta(dir[0]), delta(dir[1]), delta(dir[2]));
    let first = |p: f64, cell: i32, d: f64, s: i32| -> f64 {
        if d.abs() < 1e-9 {
            f64::INFINITY
        } else if s > 0 {
            ((cell + 1) as f64 - p) / d
        } else {
            (p - cell as f64) / -d
        }
    };
    let mut tmx = first(pos[0], bx, dir[0], sx);
    let mut tmy = first(pos[1], by, dir[1], sy);
    let mut tmz = first(pos[2], bz, dir[2], sz);
    let max_dist = 128.0f64;
    let mut t = 0.0f64;
    for _ in 0..512 {
        if t > max_dist {
            break;
        }
        let lx = bx - origin[0];
        let ly = by - origin[1];
        let lz = bz - origin[2];
        if lx >= 0
            && lz >= 0
            && (lx as usize) < model.size[0] as usize
            && (lz as usize) < model.size[2] as usize
            && ly >= 0
            && (ly as usize) < model.layers.len()
            && ui.slice(model).contains(lx as usize,ly as usize,lz as usize)
            && let Some(block) = ghost_block_at(model, lx as u16, ly as u16, lz as u16)
        {
            if !ghost_is_placed(model, origin, lx as u16, ly as u16, lz as u16) {
                return Some(([bx, by, bz], block));
            }
        }
        if tmx <= tmy && tmx <= tmz {
            t = tmx;
            tmx += tdx;
            bx += sx;
        } else if tmy <= tmz {
            t = tmy;
            tmy += tdy;
            by += sy;
        } else {
            t = tmz;
            tmz += tdz;
            bz += sz;
        }
        // 已经走到模型包围盒外且继续远离时提前结束
        let past = bx < origin[0] && sx <= 0
            || bz < origin[2] && sz <= 0
            || by < origin[1] && sy <= 0;
        let beyond = bx >= origin[0] + model.size[0] as i32 && sx >= 0
            || bz >= origin[2] + model.size[2] as i32 && sz >= 0
            || by >= origin[1] + model.layers.len() as i32 && sy >= 0;
        if past || beyond {
            break;
        }
    }
    None
}

/// 常见方块状态属性的中文短写
fn prop_value_cn(key: &str, value: &str) -> String {
    match (key, value) {
        ("facing", "north") => "北".to_string(),
        ("facing", "south") => "南".to_string(),
        ("facing", "east") => "东".to_string(),
        ("facing", "west") => "西".to_string(),
        ("facing", "up") => "上".to_string(),
        ("facing", "down") => "下".to_string(),
        ("half", "top") | ("type", "top") => "上半".to_string(),
        ("half", "bottom") | ("type", "bottom") => "下半".to_string(),
        ("type", "double") => "双层".to_string(),
        ("open", "true") => "打开".to_string(),
        ("open", "false") => "关闭".to_string(),
        _ => value.to_string(),
    }
}

/// 虚影方块的名称 / ID / 状态属性
fn ghost_text(host: &dyn ClientHost, model: &Model, block: u16) -> (String, String, String) {
    let state = model.palette.get(block as usize).map(String::as_str).unwrap_or("");
    let base = state.split('[').next().unwrap_or(state).trim();
    let key = crate::hud::resolve_key_pub(host, base);
    let mut name = crate::hud::local_name_pub(host, key, base, base.trim_start_matches("minecraft:"));
    if crate::is_fluid_state(base) {
        name = format!("{name}（水源）");
    }
    let props = state
        .split_once('[')
        .map(|(_, rest)| rest.trim_end_matches(']').trim().to_string())
        .unwrap_or_default();
    let prop_text = if props.is_empty() {
        String::new()
    } else {
        let shown: Vec<String> = props
            .split(',')
            .take(4)
            .map(|pair| {
                if let Some((k, v)) = pair.trim().split_once('=') {
                    let key = k.trim();
                    format!("{}={}", key, prop_value_cn(key, v.trim()))
                } else {
                    pair.trim().to_string()
                }
            })
            .collect();
        shown.join(" · ")
    };
    (name, base.to_string(), prop_text)
}

/// 左下角识别条：只显示虚影方块的图标和中文名
fn draw_ghost_strip(
    host: &dyn ClientHost,
    draw: &mut dyn DrawContext,
    model: &Model,
    block: u16,
    width: f32,
    height: f32,
    _auto_place: bool,
) {
    let (name, base, props) = ghost_text(host, model, block);
    let key = crate::hud::resolve_key_pub(host, &base);
    let icon_w = if key.is_some() { 14.0 } else { 0.0 };
    let detail=if props.is_empty(){base.clone()}else{props};
    let text_w=draw.text_width(&name).max(draw.text_width(&detail));
    const MARGIN:f32=5.;
    let w=(text_w+icon_w+MARGIN*2.).min((width-16.).max(8.));
    let h=29.;
    let x=8.;
    let y=(height-51.).max(8.);
    draw.fill([x, y, w, h], 0xB0100010);
    draw.fill([x, y, w, 1.0], 0x885000FF);
    draw.fill([x, y + h - 1.0, w, 1.0], 0x885000FF);
    if let Some(key) = key {
        let _ = draw.item(key, [x + MARGIN, y + 2.0], 12.0);
    }
    let shown = cut(draw, &name, (w - icon_w - MARGIN * 2.0).max(16.0));
    draw.text(&shown, [x + MARGIN + icon_w, y + 4.0], 0xFFFFFFFF, true);
    let detail=cut(draw,&detail,(w-2.*MARGIN).max(1.));draw.text(&detail,[x+MARGIN,y+17.],0xFFA8A8A8,true);
}

// Original Litematica DataManager persists render_range in per-dimension
// data. Our local X/Y/Z coordinates use the transformed schematic bounds.
// The file is separate from global preferences and server placement state.
const LAYER_SCOPE_LIMIT: usize = 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayerPrefs { axis: usize, mode: LayerMode, first: usize, last: usize }
impl LayerPrefs {
    fn initial(first:usize,legacy:Option<i32>)->Self {
        let a=legacy.filter(|n|*n>=0).map(|n|n as usize).unwrap_or(first);
        Self{axis:1,mode:if legacy.is_some_and(|n|n>=0){LayerMode::Single}else{LayerMode::All},first:a,last:a}
    }
    fn capture(ui:&Ui)->Self {
        Self{axis:ui.layer_axis.min(2),mode:ui.layer_mode,first:ui.layer.min(u16::MAX as usize),last:ui.layer_end.min(u16::MAX as usize)}
    }
    // Preserve the requested endpoints of untouched controls even when a
    // transformed/narrow schematic is displaying them clipped at its edge.
    fn edited(self,before:Self,after:Self)->Self {
        if before==after{return self}
        if before.axis!=after.axis{return after}
        let mut out=self;
        if before.mode!=after.mode {out.mode=after.mode;}
        if before.first!=after.first {out.first=after.first;}
        if before.mode!=after.mode&&after.mode==LayerMode::Range {out.last=out.first;}
        else if before.last!=after.last {out.last=after.last;}
        if out.mode==LayerMode::Range&&out.first>out.last{out.last=out.first;}
        out
    }
    fn apply(self,ui:&mut Ui,size:[i32;3]) {
        let axis=self.axis.min(2);
        let top=size[axis].saturating_sub(1).max(0) as usize;
        let mut first=self.first.min(top);
        let mut last=self.last.min(top);
        if self.mode==LayerMode::Range && first>last {std::mem::swap(&mut first,&mut last);}
        ui.layer_axis=axis;ui.layer_mode=self.mode;ui.layer=first;ui.layer_end=last;
        ui.auto_place=false;
    }
    fn encode(self,key:&str)->Vec<u8> {
        let mode=match self.mode {LayerMode::All=>0,LayerMode::Single=>1,LayerMode::Above=>2,LayerMode::Below=>3,LayerMode::Range=>4};
        let mut b=Vec::with_capacity(12+key.len());
        b.extend(b"LPR1");b.push(self.axis as u8);b.push(mode);
        b.extend((self.first as u16).to_le_bytes());b.extend((self.last as u16).to_le_bytes());
        b.extend((key.len() as u16).to_le_bytes());b.extend(key.as_bytes());b
    }
    fn decode(bytes:&[u8],key:&str)->Option<Self> {
        if bytes.len()<12||&bytes[..4]!=b"LPR1"||bytes[4]>2{return None}
        let mode=match bytes[5]{0=>LayerMode::All,1=>LayerMode::Single,2=>LayerMode::Above,3=>LayerMode::Below,4=>LayerMode::Range,_=>return None};
        let len=u16::from_le_bytes(bytes[10..12].try_into().ok()?) as usize;
        if len==0||len>LAYER_SCOPE_LIMIT||bytes.len()!=12+len||&bytes[12..]!=key.as_bytes(){return None}
        let first=u16::from_le_bytes(bytes[6..8].try_into().ok()?) as usize;
        let last=u16::from_le_bytes(bytes[8..10].try_into().ok()?) as usize;
        if mode==LayerMode::Range&&first>last{return None}
        Some(Self{axis:bytes[4] as usize,mode,first,last})
    }
}
fn layer_scope_key(save:Option<&str>,address:Option<&str>,dim:&str)->Option<String>{
    let (kind,id)=if let Some(s)=save.filter(|s|!s.trim().is_empty()){("s",s)}
    else{("m",address.filter(|s|!s.trim().is_empty())?)};
    if dim.is_empty()||dim.len()>256||id.len()>512{return None}
    // Length prefix avoids ambiguities. No display name fallback: two saves
    // can have the same name. The exact key in the file also checks hash collisions.
    Some(format!("{kind}{}:{id}{dim}",id.len()))
}
fn layer_scope(host:&dyn ClientHost)->Option<String>{
    let server=host.client_session().client_server()?;
    let dim=host.local_player()?.level(host)?.dimension().id(host)?;
    if lock_server_dim().as_deref()!=Some(dim.as_str()){return None}
    layer_scope_key(server.save_folder.as_deref(),server.address.as_deref(),&dim)
}
fn layer_scope_file(key:&str)->String{
    let hash=key.as_bytes().iter().fold(0xcbf29ce484222325u64,|h,b|(h^u64::from(*b)).wrapping_mul(0x100000001b3));
    format!("projection_range_{hash:016x}.cfg")
}
#[derive(Default)]
struct LayerState { key:Option<String>,current:Option<LayerPrefs>,written:Option<LayerPrefs>,write_blocked:bool,dirty:bool }
impl LayerState {
    // Loading/rotating only selects an existing request; the initial default
    // or legacy server value is session state, not an explicit disk edit.
    fn select_for_model(&mut self,first:usize,legacy:Option<i32>)->LayerPrefs {
        *self.current.get_or_insert_with(||LayerPrefs::initial(first,legacy))
    }
    fn edit(&mut self,before:LayerPrefs,after:LayerPrefs) {
        if before==after{return}
        let previous=self.current.unwrap_or(before);
        let edited=previous.edited(before,after);
        if edited!=previous {self.current=Some(edited);self.dirty=self.current!=self.written;}
    }
    fn pending_write(&self)->Option<LayerPrefs>{
        if self.write_blocked||!self.dirty||self.current==self.written{None}else{self.current}
    }
}
static LAYER_PREFS:Mutex<LayerState>=Mutex::new(LayerState{key:None,current:None,written:None,write_blocked:false,dirty:false});
fn record_layer_edit(before:LayerPrefs,ui:&Ui){
    lock(&LAYER_PREFS).edit(before,LayerPrefs::capture(ui));
}
fn flush_layer_range(host:&dyn ClientHost){
    let (key,pref)={
        let state=lock(&LAYER_PREFS);
        let (Some(key),Some(pref))=(&state.key,state.pending_write())else{return};
        (key.clone(),pref)
    };
    if let Ok(path)=ConfigPath::new(&layer_scope_file(&key)) {
        if host.data_files().write(&path,&pref.encode(&key)).is_ok(){
            let mut s=lock(&LAYER_PREFS);if s.key.as_deref()==Some(&key){s.written=Some(pref);s.dirty=s.current!=s.written;}
        }else{
            // Keep dirty state for retry. No claim of success.
            set_status("渲染范围保存失败，将重试。",true);
        }
    }
}
fn reset_layer_session(){
    clear_local_blueprint();
    *lock(&LAYER_PREFS)=LayerState::default();
    *lock(&WANT)=None;*lock(&PARSING)=None;*lock(&RESTORE)=None;*lock(&PRESERVE_ORIGIN)=None;
    *lock(&AIM_GHOST)=None;lock(&VANILLA_PENDING).clear();
    if let Some(ui)=lock(&UI).as_mut(){
        ui.layer_mode=LayerMode::All;ui.layer_axis=1;ui.layer=0;ui.layer_end=0;
        ui.auto_place=false;ui.screen=Screen::Closed;
    }
}
fn finish_layer_session(host:&dyn ClientHost){
    flush_layer_range(host);
    release_spirit_on_level_change(host);
    SPIRIT_AFTER_LOAD.store(false,Ordering::Relaxed);
    AUTO_UNLOAD_HAD_SPIRIT.store(false,Ordering::Relaxed);
    AUTO_UNLOAD_ACK.store(false,Ordering::Relaxed);
    reset_layer_session();
}
fn update_layer_scope(host:&dyn ClientHost){
    let Some(key)=layer_scope(host)else{return};
    let old=lock(&LAYER_PREFS).key.clone();
    if old.as_deref()==Some(&key){return}
    if old.is_some(){finish_layer_session(host);}
    let (saved,blocked)= match ConfigPath::new(&layer_scope_file(&key)){
        Ok(path)=>match host.data_files().read(&path){
            Ok(bytes)=>match LayerPrefs::decode(&bytes,&key){Some(v)=>(Some(v),false),None=>(None,true)},
            Err(mod_api::ConfigFileError::NotFound)=>(None,false),
            Err(_)=>(None,true),
        },
        Err(_)=>(None,true),
    };
    {
        let mut s=lock(&LAYER_PREFS);
        s.key=Some(key);s.written=saved;s.write_blocked=blocked;
        if saved.is_some(){s.current=saved;s.dirty=false;}
    }
    if let Some(pref)=saved&&let Some(model)=lock(&MODEL).clone()&&let Some(ui)=lock(&UI).as_mut(){
        pref.apply(ui,model.size);ui.auto_place=false;clear_easy_hold();*lock(&AIM_GHOST)=None;
    }
    if blocked {set_status("渲染范围存档无法读取，原文件已保留。",true);}
}

const LAYOUT_FILE: &str = "ui_layout.txt";
const VISUAL_PREFS_FILE:&str="projection_view_v1.cfg";
static PREFS_LAST:Mutex<Option<[u8;7]>>=Mutex::new(None);
fn view_prefs(ui:&Ui)->[u8;7]{
 let bits=u8::from(ui.show_blocks)|(u8::from(ui.show_verifier)<<1)|(u8::from(ui.show_outline)<<2)|(u8::from(ui.show_info)<<3)|(u8::from(ui.original_colors)<<5)|(u8::from(ui.auto_use_hold)<<6)|(u8::from(ui.placement_restriction)<<7);
 [b'L',b'P',b'V',b'2',bits,ui.alpha_slot.min(2),u8::from(ui.auto_layer)]
}
fn apply_view_prefs(ui:&mut Ui,bytes:&[u8])->bool{
 let Ok(a)=<[u8;7]>::try_from(bytes)else{return false};
 let old=&a[..4]==b"LPV1";
 if (!old&&&a[..4]!=b"LPV2")||(old&&a[4]&0x80!=0)||a[5]>2||a[6]>1{return false}
 let bits=a[4];ui.show_blocks=bits&1!=0;ui.show_verifier=bits&2!=0;ui.show_outline=bits&4!=0;ui.show_info=bits&8!=0;
 // Bit 4 was the removed material HUD. Older LPV1/LPV2 files remain valid.
 ui.original_colors=bits&32!=0;ui.auto_use_hold=bits&64!=0;ui.placement_restriction=!old&&bits&128!=0;ui.alpha_slot=a[5];ui.auto_layer=a[6]!=0;
 true
}
fn load_view_prefs(host:&dyn ClientHost){
 let mut guard=lock(&UI);let ui=guard.get_or_insert_with(Ui::default);
 if let Ok(path)=ConfigPath::new(VISUAL_PREFS_FILE)&&let Ok(data)=host.data_files().read(&path){let _=apply_view_prefs(ui,&data);}
 *lock(&PREFS_LAST)=Some(view_prefs(ui));
}
fn save_view_prefs(host:&dyn ClientHost){
 let data=view_prefs(&lock(&UI).clone().unwrap_or_default());
 if *lock(&PREFS_LAST)==Some(data){return}
 if let Ok(path)=ConfigPath::new(VISUAL_PREFS_FILE)&&host.data_files().write(&path,&data).is_ok(){*lock(&PREFS_LAST)=Some(data);}
}
fn verification_kind<S:PartialEq,B:PartialEq>(actual:S,wanted:S,actual_block:B,wanted_block:B,air:bool)->Option<u8>{
 if air{Some(0)}else if actual==wanted{None}else if actual_block==wanted_block{Some(3)}else{Some(1)}
}
fn verifier_color(kind:u8,original:bool)->(u32,u32){
 if original{match kind{0=>(0x33B3E6,0x2C),1=>(0xFF3333,0x4C),2=>(0xFF4CE6,0x4C),_=>(0xFF9010,0x4C)}}
 else{match kind{0=>(0xFF4040,0xB0),1=>(0xFF2020,0xB0),2=>(0x40A0FF,0xB0),_=>(0xFFA000,0xB0)}}
}


/// 读取拖动保存的悬浮按钮位置（存在模组数据目录的 ui_layout.txt）
fn load_ui_layout(host: &dyn ClientHost) {
    let Ok(path) = ConfigPath::new(LAYOUT_FILE) else { return };
    let Ok(bytes) = host.data_files().read(&path) else { return };
    let Ok(text) = std::str::from_utf8(&bytes) else { return };
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("tab=") else { continue };
        let mut parts = rest.split(',');
        let (Some(xs), Some(ys)) = (parts.next(), parts.next()) else { continue };
        if let (Ok(x), Ok(y)) = (xs.trim().parse::<f32>(), ys.trim().parse::<f32>()) {
            *lock(&TAB_POS) = Some([x, y]);
        }
    }
}

/// 悬浮「投影」按钮左上角：拖过就用拖到的位置（夹在屏幕内），没拖过用默认位置
fn tab_origin(width: f32, height: f32) -> [f32; 2] {
    let mut pos = lock(&TAB_POS);
    let saved = pos.unwrap_or([MARGIN, MARGIN]);
    let x = saved[0].clamp(0.0, (width - TAB_W).max(0.0));
    let y = saved[1].clamp(0.0, (height - TAB_H).max(0.0));
    *pos = Some([x, y]);
    [x, y]
}

/// 绘制入口：关闭时左上角一个「投影」按钮；打开后是仿 Litematica 的全屏主菜单
fn draw(host: &dyn ClientHost, draw: &mut dyn DrawContext) {
    let [width, height] = draw.size();
    *lock(&SCREEN) = [width, height];
    let mut hits: Vec<(Target, [f32; 4])> = Vec::new();
    if host.local_player().is_none() {
        *lock(&RECT) = [0.0; 4];
        *lock(&HITS) = hits;
        return;
    }
    let ui = lock(&UI).clone().unwrap_or_default();

    if ui.screen == Screen::Closed {
        if lock(&SPIRIT).is_some() {
            let rect = draw_spirit_overlay(draw, width, height, &mut hits);
            *lock(&RECT) = rect;
            *lock(&HITS) = hits;
            return;
        }
        if ui.position_edit && lock(&MODEL).is_some(){
            let rect=draw_position_editor(draw,width,height,&mut hits);
            *lock(&RECT)=rect;*lock(&HITS)=hits;return;
        }
        let tp = tab_origin(width, height);
        let rect = [tp[0], tp[1], TAB_W, TAB_H];
        let mut hits = vec![(Target::Tab, rect)];
        let _ = draw.widget_button(rect, &Text::literal("投影"), true, hover(rect));
        // 保存选点进行中：在旁边挂一个「记②/记③」快选按钮，对准后一下点完，不用开菜单
        let next = if !ui.save_flow {
            0
        } else if ui.save_p1.is_none() {
            1
        } else if ui.save_p2.is_none() {
            2
        } else if ui.save_p3.is_none() {
            3
        } else {
            0
        };
        let mut area = rect;
        if (2..=3).contains(&next) {
            // 跟随主按钮：优先放右侧，贴右边界时放到正下方
            let mut mx = tp[0] + TAB_W + 4.0;
            let mut my = tp[1];
            if mx + TAB_W > width - 2.0 {
                mx = tp[0];
                my = tp[1] + TAB_H + 4.0;
            }
            my = my.clamp(0.0, (height - TAB_H).max(0.0));
            let mark = [mx, my, TAB_W, TAB_H];
            let label = if next == 2 { "记②" } else { "记③" };
            let _ = draw.widget_button(mark, &Text::literal(label), true, hover(mark));
            hits.push((Target::SavePoint(next), mark));
            let x0 = rect[0].min(mark[0]);
            let y0 = rect[1].min(mark[1]);
            let x1 = (rect[0] + rect[2]).max(mark[0] + mark[2]);
            let y1 = (rect[1] + rect[3]).max(mark[1] + mark[3]);
            area = [x0, y0, x1 - x0, y1 - y0];
        }
        if next==0 && lock(&MODEL).is_some(){
            let mut mx=tp[0]+TAB_W+4.;let mut my=tp[1];
            if mx+TAB_W>width-2.{mx=tp[0];my=if tp[1]+2.*TAB_H+4.<=height{tp[1]+TAB_H+4.}else{(tp[1]-TAB_H-4.).max(0.)};}
            let pos=[mx,my,TAB_W.min(width),TAB_H.min(height)];
            let _=draw.widget_button(pos,&Text::literal("定位"),true,hover(pos));
            hits.push((Target::PositionOpen,pos));
            let x=area[0].min(pos[0]);let y=area[1].min(pos[1]);
            area=[x,y,(area[0]+area[2]).max(pos[0]+pos[2])-x,(area[1]+area[3]).max(pos[1]+pos[3])-y];
        }
        *lock(&RECT) = area;
        *lock(&HITS) = hits;
        // 准星指向虚影方块时显示方块信息卡，并在世界渲染里高亮该格
        if let Some(model) = lock(&MODEL).clone()
            && ui.preview && ui.show_blocks && ui.show_info
            && let Some((pos, block)) = *lock(&AIM_GHOST)
        {
            let _ = pos;
            draw_ghost_strip(host, draw, &model, block, width, height, ui.auto_place);
        }
        return;
    }
    *lock(&RECT) = [0.0, 0.0, width, height];
    // 打开投影菜单后加一层半透明黑色背景；保存建筑时需要看清世界里的选区边框，用更淡的遮罩
    draw.fill(
        [0.0, 0.0, width, height],
        match ui.screen {
            Screen::Save => 0x70000000,
            Screen::Placement => 0x28000000,
            _ => 0xB4000000,
        },
    );

    match ui.screen {
        Screen::Main => draw_main(host, draw, width, height, &ui, &mut hits),
        Screen::Files => draw_files(draw, width, height, &ui, &mut hits),
        Screen::Config => draw_config(draw, width, height, &ui, &mut hits),
        Screen::Manager => draw_manager(draw, width, height, &ui, &mut hits),
        Screen::Tasks => draw_notice(
            draw,
            width,
            height,
            "任务管理器",
            &[
                "当前为「手动搭建」模式：不会自动放置方块。",
                "选好投影后，照着世界里的彩色虚影自己搭即可。",
                "需要挪位置时，使用「准星重新定位」。",
            ],
            &mut hits,
        ),
        Screen::Region => draw_notice(
            draw,
            width,
            height,
            "区域编辑器",
            &[
                "手动搭建模式不需要区域选区。",
                "投影虚影只是客户端预览，不会改动世界。",
                "请直接按虚影位置放置方块；落点可用「准星重新定位」。",
            ],
            &mut hits,
        ),
        Screen::Browser => draw_notice(
            draw,
            width,
            height,
            "选区浏览器",
            &[
                "手动搭建模式不保存选区。",
                "如需整体移动投影，请先对准落点，再点「准星重新定位」。",
            ],
            &mut hits,
        ),
        Screen::Placement => draw_placement(draw, width, height, &ui, &mut hits),
        Screen::Materials => draw_materials(host, draw, width, height, &ui, &mut hits),
        Screen::Verifier => draw_verifier(draw,width,height,&ui,&mut hits),
        Screen::Layer => draw_layer(host, draw, width, height, &ui, &mut hits),
        Screen::Auto => draw_auto(draw, width, height, &ui, &mut hits),
        Screen::Save => draw_save(host, draw, width, height, &ui, &mut hits),
        Screen::Replace => draw_replace(host, draw, width, height, &ui, &mut hits),
        Screen::Closed => {}
    }
    *lock(&HITS) = hits;
}

/// 灵魂出窍调整时顶部的小面板：虚影固定在原地，玩家飞着对准后用「吸附准星」+ 微调按钮定位。
/// 是否处于旧版调整位置状态
pub fn spirit_active() -> bool {
    lock(&SPIRIT).is_some()
}

fn draw_spirit_overlay(
    draw: &mut dyn DrawContext,
    width: f32,
    height: f32,
    hits: &mut Vec<(Target, [f32; 4])>,
) -> [f32; 4] {
    // 旧版位置调整面板位于右侧居中
    let panel_w = 172.0_f32.min((width - 8.0).max(120.0));
    let pad = 5.0;
    let inner = panel_w - pad * 2.0;
    let btn_h = 19.0;
    let gap = 2.0;
    let btn_top = 39.0;
    let rows = 7.0_f32;
    let panel_h = btn_top + rows * btn_h + (rows - 1.0) * gap + 5.0;
    let x = (width - panel_w - 3.0).max(3.0);
    let y = (((height - panel_h) * 0.5) - 10.0).clamp(3.0, (height - panel_h - 3.0).max(3.0));
    let h = panel_h.min((height - y).max(40.0));
    draw.fill([x, y, panel_w, h], 0xC0100014);
    draw.fill([x, y, panel_w, 1.0], 0xFF7FD4FF);
    draw.fill([x, y + h - 1.0, panel_w, 1.0], 0xFF7FD4FF);
    draw.fill([x, y, 2.0, h], 0xFF7FD4FF);

    // 标题行
    draw.text("调整位置", [x + 7.0, y + 3.0], 0xFFFFFFFF, true);
    let tag = "虚影固定";
    let tag_w = draw.text_width(tag);
    draw.text(tag, [x + panel_w - tag_w - 6.0, y + 3.0], 0xFFA8A8A8, true);

    // 落点坐标 + 操作提示
    let coord = match *lock(&ORIGIN) {
        Some(o) => format!("落点 X {} Y {} Z {}", o[0], o[1], o[2]),
        None => "还没有落点".to_string(),
    };
    let coord = cut(draw, &coord, inner);
    draw.text(&coord, [x + 7.0, y + 16.0], 0xFF7FD4FF, true);
    let hint = cut(draw, "对准目标点后点「吸附准星」", inner);
    draw.text(&hint, [x + 7.0, y + 27.0], 0xFFA8A8A8, true);

    let bx = x + pad;
    let step = *lock(&STEP);
    let rot = *lock(&ROT);
    let mir = *lock(&MIRROR);
    let mut by = y + btn_top;

    // 第 1 行：吸附准星（整行）
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[(Target::Button(Btn::Aim), "吸附准星".to_string())],
        hits,
    );
    by += btn_h + gap;
    // 第 2 行：X 微调
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[
            (Target::Button(Btn::MoveX(-1)), format!("X−{step}")),
            (Target::Button(Btn::MoveX(1)), format!("X＋{step}")),
        ],
        hits,
    );
    by += btn_h + gap;
    // 第 3 行：Y 微调
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[
            (Target::Button(Btn::MoveY(-1)), format!("Y−{step}")),
            (Target::Button(Btn::MoveY(1)), format!("Y＋{step}")),
        ],
        hits,
    );
    by += btn_h + gap;
    // 第 4 行：Z 微调
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[
            (Target::Button(Btn::MoveZ(-1)), format!("Z−{step}")),
            (Target::Button(Btn::MoveZ(1)), format!("Z＋{step}")),
        ],
        hits,
    );
    by += btn_h + gap;
    // 第 5 行：旋转 / 镜像
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[
            (Target::Button(Btn::Rotate), format!("旋转:{}°", (rot & 3) * 90)),
            (Target::Button(Btn::Mirror), format!("镜像:{}", if mir { "开" } else { "关" })),
        ],
        hits,
    );
    by += btn_h + gap;
    // 第 6 行：步长 / 取消
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[
            (Target::Button(Btn::Step), format!("步长:{step}格")),
            (Target::SpiritCancel, "取消".to_string()),
        ],
        hits,
    );
    by += btn_h + gap;
    // 第 7 行：确认位置（整行）
    draw_touch_buttons(
        draw,
        bx,
        by,
        inner,
        btn_h,
        &[(Target::SpiritConfirm, "确认位置".to_string())],
        hits,
    );
    [x, y, panel_w, h]
}

// Compact mobile HUD: only its actual buttons consume touch. Leave the
// world visible and the entire right side available for camera gestures.
fn position_editor_layout(width:f32,height:f32,count:usize)->([f32;4],Vec<[f32;4]>){
    let w=(width*0.46).min(176.).max(1.);
    let pad=3.;let gap=2.;
    let rows=count.div_ceil(2).max(1);
    let y=(height*if rows<=2{0.20}else{0.06}).max(1.);
    let top=29.;
    let bh=((height*0.72-top-(rows-1)as f32*gap-2.*pad)/rows as f32).clamp(1.,24.);
    let rw=((w-pad*2.-gap)/2.).max(1.);
    let rects=(0..count).map(|i|[4.+pad+(i%2)as f32*(rw+gap),y+top+(i/2)as f32*(bh+gap),rw,bh]).collect();
    ([4.,y,w,top+rows as f32*bh+(rows-1)as f32*gap+pad],rects)
}
fn position_targets(step:i32,rot:u8,mirror:bool)->[(Target,String);12]{
    [
        (Target::Button(Btn::Aim),"准星中心".into()),
        (Target::Button(Btn::AimCorner),"准星原点".into()),
        (Target::Button(Btn::MoveX(-1)),format!("X−{step}")),
        (Target::Button(Btn::MoveX(1)),format!("X＋{step}")),
        (Target::Button(Btn::MoveY(-1)),format!("Y−{step}")),
        (Target::Button(Btn::MoveY(1)),format!("Y＋{step}")),
        (Target::Button(Btn::MoveZ(-1)),format!("Z−{step}")),
        (Target::Button(Btn::MoveZ(1)),format!("Z＋{step}")),
        (Target::Button(Btn::Step),format!("步长:{step}")),
        (Target::Button(Btn::Rotate),format!("旋转:{}°",u32::from(rot&3)*90)),
        (Target::Button(Btn::Mirror),format!("镜像:{}",if mirror{"开"}else{"关"})),
        (Target::PositionDone,"确认位置".into()),
    ]
}
fn draw_position_editor(draw:&mut dyn DrawContext,width:f32,height:f32,hits:&mut Vec<(Target,[f32;4])>)->[f32;4]{
    let advanced=lock(&UI).as_ref().is_some_and(|ui|ui.position_advanced);
    let targets=if advanced{position_targets(*lock(&STEP),*lock(&ROT),*lock(&MIRROR)).to_vec()}else{
        vec![(Target::Button(Btn::Aim),"准星中心".into()),(Target::Button(Btn::AimCorner),"准星原点".into()),
             (Target::PositionAdvanced,"微调/旋转".into()),(Target::PositionDone,"确认位置".into())]
    };
    let (panel,rects)=position_editor_layout(width,height,targets.len());
    let [x,y,w,_]=panel;
    draw.fill(panel,0xBF101018);
    draw.text("投影定位",[x+3.,y+2.],ACCENT,true);
    if advanced{
        let back=[x+w-36.,y+1.,32.,9.];
        let _=draw.widget_button(back,&Text::literal("简洁"),true,hover(back));
        hits.push((Target::PositionAdvanced,back));
    }
    let coord=lock(&ORIGIN).map(|o|format!("X{} Y{} Z{}",o[0],o[1],o[2])).unwrap_or_else(||"未选落点".into());
    let coord=cut(draw,&coord,(w-6.).max(1.));draw.text(&coord,[x+3.,y+11.],TEXT,true);
    let (status,bad)=lock(&STATUS).clone().filter(|(t,_)|!t.is_empty()).unwrap_or(("对准地面后点击定位".into(),false));
    let pending=position_pending();
    let status=if pending{"正在加载投影…"}else{&status};
    let status=cut(draw,status,(w-6.).max(1.));draw.text(&status,[x+3.,y+20.],if bad{MISS}else{DIM},true);
    for ((target,label),rect) in targets.into_iter().zip(rects){
        let enabled=!pending;
        let label=cut(draw,&label,(rect[2]-4.).max(1.));
        let _=draw.widget_button(rect,&Text::literal(label),enabled,hover(rect));
        if enabled{hits.push((target,rect));}
    }
    panel
}

fn screen_title(draw: &mut dyn DrawContext, width: f32, title: &str, back_label: &str, hits: &mut Vec<(Target, [f32; 4])>) {
    // Keep the entire navigation inside the established left touch-safe zone.
    let safe=(width*0.56).max(20.);
    let bw=(safe*0.40).clamp(38.,98.).min((safe-10.).max(1.));
    let bx=(safe-bw-4.).max(4.);
    let title=cut(draw,title,(bx-10.).max(1.));
    let back=cut(draw,back_label,(bw-8.).max(1.));
    draw.text(&title,[6.,12.],0xFFFFFFFF,true);
    let rect=[bx,8.,bw,22.];
    let _=draw.widget_button(rect,&Text::literal(back),true,hover(rect));
    hits.push((Target::Back,rect));
}

/// Restore the original menu-style navigation without placing any touch
/// target under the game minimap in the top-right area. Keep existing
/// NCLR-specific construction options on an explicit second page.
fn main_grid(width:f32,height:f32,count:usize)->(Vec<[f32;4]>,[[f32;4];3],f32){
    let panel=(width*0.56).min(430.).max(1.);
    let margin=(panel*0.035).clamp(4.,12.);
    let gap=4.;
    let nav_y=(height-26.).max(1.);
    let top=36.;
    let rows=count.div_ceil(2).max(1);
    let h=((nav_y-top-4.-gap*(rows-1)as f32)/rows as f32).clamp(1.,30.);
    let w=((panel-2.*margin-gap)/2.).max(1.);
    let mut rects=Vec::with_capacity(count);
    for i in 0..count{rects.push([margin+(i%2)as f32*(w+gap),top+(i/2)as f32*(h+gap),w,h]);}
    let nav_w=((panel-2.*margin-2.*gap)/3.).max(1.);
    let nav=std::array::from_fn(|i|[margin+i as f32*(nav_w+gap),nav_y,nav_w,22.]);
    (rects,nav,panel)
}
fn draw_main(_host: &dyn ClientHost, draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    let main=[
        (Target::Main(MainBtn::Load),"加载原理图"),
        (Target::Main(MainBtn::PlaceList),"调整投影位置"),
        (Target::Main(MainBtn::Materials),"材料清单"),
        (Target::Main(MainBtn::Verifier),"原理图校验器"),
        (Target::Main(MainBtn::RegionEditor),"区域选择编辑"),
        (Target::Main(MainBtn::SelectionBrowser),"区域选择列表"),
        (Target::Main(MainBtn::Config),"配置菜单"),
        (Target::Main(MainBtn::Manager),"蓝图管理"),
        (Target::Main(MainBtn::Tasks),"任务管理"),
        (Target::Main(MainBtn::Layer),"渲染层"),
    ];
    let extended=[
        (Target::Main(MainBtn::PlaceList),"调整投影位置"),
        (Target::Main(MainBtn::SaveWorld),"保存当前建筑"),
        (Target::Main(MainBtn::UnloadBlueprint),"卸载蓝图"),
        (Target::Main(MainBtn::Auto),"自动放置"),
        (Target::Main(MainBtn::QuickBuild),"一键搭建"),
        (Target::ChestBuild,"扫描箱子搭建"),
        (Target::Main(MainBtn::SelectionMode),"区域选择模式"),
    ];
    let page=ui.main_page.min(1);
    let buttons:&[(Target,&str)]=if page==0{&main}else{&extended};
    let (rects,nav,panel)=main_grid(width,height,buttons.len());
    let title=format!("投影搭建器 v{}",env!("CARGO_PKG_VERSION"));
    let title=cut(draw,&title,panel-10.);draw.text(&title,[8.,6.],0xFFFFFFFF,true);
    let desc=match lock(&MODEL).as_ref(){
        Some(m)=>format!("{} · {}×{}×{} · {} 格",m.name,m.size[0],m.size[1],m.size[2],m.total),
        None=>"未加载蓝图".into(),
    };
    let desc=cut(draw,&desc,panel-12.);draw.text(&desc,[8.,21.],0xFFA8A8A8,true);
    for ((target,label),rect) in buttons.iter().zip(rects){
        let fitted=cut(draw,label,(rect[2]-8.).max(1.));
        let _=draw.widget_button(rect,&Text::literal(fitted),true,hover(rect));
        hits.push((*target,rect));
    }
    for (i,(label,target,selected)) in [
        ("原版菜单",Target::MainPage(0),page==0),
        ("搭建功能",Target::MainPage(1),page==1),
        ("返回游戏",Target::Close,false),
    ].into_iter().enumerate(){
        let _=draw.widget_button(nav[i],&Text::literal(label),true,selected||hover(nav[i]));
        hits.push((target,nav[i]));
    }
    // Right side remains informational only, avoiding the existing minimap
    // touch interception problem. Compact screens keep their entire menu.
    let right=width-panel-14.;
    if right>=95. && height>=130.{
        let mut lines=vec![lock(&MODEL).as_ref().map(|m|ui.range_name(m)).unwrap_or_else(||ui.mode_name().into()),
            format!("自动放置：{}",if ui.auto_place{"开"}else{"关"})];
        if let Some(origin)=*lock(&ORIGIN){lines.push(format!("X {} Y {} Z {}",origin[0],origin[1],origin[2]));}
        let (shown,available)=*lock(&PREVIEW_STAT);
        if available>0{lines.push(format!("虚影 {shown}/{available}"));}
        if let Some((t,_))=lock(&STATUS).as_ref(){lines.push(t.clone());}
        for (i,line) in lines.iter().enumerate(){let fitted=cut(draw,line,right);draw.text(&fitted,[panel+6.,44.+i as f32*16.],0xFFA8A8A8,true);}
    }
}

#[cfg(test)]
#[test]
fn restored_main_menu_controls_fit_touch_screens(){
    for (w,h) in [(240.,180.),(320.,240.),(480.,270.),(1024.,768.)]{
        let (rects,nav,panel)=main_grid(w,h,10);
        let all:Vec<_>=rects.into_iter().chain(nav).collect();
        for (i,a) in all.iter().enumerate(){
            assert!(a[0]>=0.&&a[1]>=0.&&a[0]+a[2]<=panel+0.01&&a[1]+a[3]<=h+0.01);
            for b in all.iter().skip(i+1){
                assert!(a[0]+a[2]<=b[0]+0.01||b[0]+b[2]<=a[0]+0.01||a[1]+a[3]<=b[1]+0.01||b[1]+b[3]<=a[1]+0.01);
            }
        }
    }
}

/// 材料清单：图标 + 本地化名称 + 总计/已有/缺失 + 每行 替换 / 忽略 按钮
/// 蓝图需求缓存：换蓝图才重算，别每帧把几十万段重扫一遍
fn local_need_base(model: &Model) -> Vec<(String, i32)> {
    model.materials.iter().map(|(base,count)| {
        let id = if base.contains(':') { base.clone() } else { format!("minecraft:{base}") };
        (id,(*count).min(i32::MAX as u64) as i32)
    }).collect()
}

/// 本机统计的材料需求：Vec<(显示名, 需要数量, 背包已有数量)>
fn local_materials(host: &dyn ClientHost, model: &Model) -> Vec<(String, i32, i32)> {
    let mut have_items: HashMap<ItemKey, i32> = HashMap::new();
    if let Some(player) = host.local_player()
        && let Some(slots) = player.inventory_slots(host)
    {
        for (slot, stack) in slots {
            if slot > 35 || stack.count() == 0 {
                continue;
            }
            *have_items.entry(stack.item()).or_insert(0) += stack.count() as i32;
        }
    }
    local_need_base(model)
        .into_iter()
        .map(|(base, count)| {
            let key = crate::hud::resolve_key_pub(host, &base);
            let have = key
                .and_then(|key| have_items.get(&key).copied())
                .unwrap_or(0);
            let label = crate::hud::local_name_pub(host, key, &base, &base);
            (label, count, have)
        })
        .collect()
}

fn draw_materials(host: &dyn ClientHost, draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "材料清单", "返回主菜单", hits);
    let x = (width * 0.05).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 38.0;
    let model = lock(&MODEL).clone();
    let Some(model) = model else {
        text_line(draw, "还没加载蓝图：先返回主菜单点「加载蓝图」", 0xFFA8A8A8, x, col_w, &mut y);
        *lock(&MAT_RECT) = [0.0; 4];
        return;
    };
    let mat = lock(&MAT_LIST).clone().filter(|m| m.source == model.name);
    let Some(mat) = mat else {
        // 原版服务器没装模组：用本机统计（背包已有 + 需求）列出来，一样能看缺多少
        let rows = local_materials(host, &model);
        let row_h = 21.0;
        let avail = height - y - 78.0;
        let show = ((avail / row_h).floor() as usize).clamp(4, 16);
        let max_scroll = rows.len().saturating_sub(show);
        let scroll = (*lock(&MAT_SCROLL)).min(max_scroll);
        *lock(&MAT_SCROLL) = scroll;
        *lock(&MAT_VISIBLE_ROWS) = show;
        *lock(&MAT_RECT) = [x, y, col_w, (show as f32 * row_h).min(avail)];
        let total_need: i32 = rows.iter().map(|r| r.1).sum();
        let total_have: i32 = rows.iter().map(|r| r.2).sum();
        text_line(
            draw,
            &format!(
                "{} · {} 种材料 · 共需 {} · 背包已有 {} · 本机统计（服务器未装模组）",
                model.name,
                rows.len(),
                total_need,
                total_have
            ),
            0xFFA8A8A8,
            x,
            col_w,
            &mut y,
        );
        draw.text("物品", [x + 20.0, y], 0xFFD0D0D0, true);
        draw.text("总计", [x + col_w * 0.55, y], 0xFFD0D0D0, true);
        draw.text("已有", [x + col_w * 0.68, y], 0xFFD0D0D0, true);
        draw.text("缺失", [x + col_w * 0.82, y], 0xFFD0D0D0, true);
        y += 15.0;
        for (label, need, have) in rows.iter().skip(scroll).take(show) {
            let miss = (need - have).max(0);
            let name = cut(draw, label, col_w * 0.5);
            draw.text(&name, [x + 20.0, y], 0xFFFFFFFF, true);
            draw.text(&need.to_string(), [x + col_w * 0.55, y], 0xFFFFFFFF, true);
            draw.text(&have.to_string(), [x + col_w * 0.68, y], 0xFF7FD4FF, true);
            draw.text(
                &miss.to_string(),
                [x + col_w * 0.82, y],
                if miss > 0 { 0xFFFF6060 } else { 0xFF6BE58C },
                true,
            );
            y += row_h;
        }
        let note = format!(
            "显示 {}-{}/{}（上下滑动查看剩余）· 替换/忽略需要服务端也装本模组",
            (scroll + 1).min(rows.len()),
            (scroll + show).min(rows.len()),
            rows.len()
        );
        let note = cut(draw, &note, col_w);
        draw.text(&note, [x, height - 22.0], 0xFFA8A8A8, true);
        return;
    };

    // 过滤 + 单页滑动
    let indices: Vec<usize> = mat
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| !ui.hide_full || row.ignored || row.have < row.need)
        .map(|(i, _)| i)
        .collect();
    let total_need: i64 = mat.rows.iter().map(|r| r.need.max(0) as i64).sum();
    let total_have: i64 = mat.rows.iter().map(|r| r.have.max(0) as i64).sum();
    let total_built: i64 = mat.rows.iter().map(|r| r.built.max(0) as i64).sum();
    let row_h = 21.0;
    let avail = height - y - 78.0;
    let rows = ((avail / row_h).floor() as usize).clamp(4, 14);
    *lock(&MAT_VISIBLE_ROWS) = rows;
    let max_scroll = indices.len().saturating_sub(rows);
    let scroll = (*lock(&MAT_SCROLL)).min(max_scroll);
    *lock(&MAT_SCROLL) = scroll;

    draw_buttons(
        draw,
        x,
        y,
        col_w,
        &[
            (Target::MatHideFull, if ui.hide_full { "隐藏不缺材料：开".to_string() } else { "隐藏不缺材料：关".to_string() }),
        ],
        hits,
    );
    y += 24.0;
    // 表头
    let col_item = x + 20.0;
    let col_need = x + col_w * 0.48;
    let col_have = x + col_w * 0.60;
    let col_miss = x + col_w * 0.71;
    let btn_w = (col_w * 0.105).clamp(42.0, 64.0);
    let btn_rep = x + col_w - btn_w * 2.0 - 4.0;
    let btn_ign = x + col_w - btn_w;
    draw.text("物品", [col_item, y], 0xFFD0D0D0, true);
    draw.text("总计", [col_need, y], 0xFFD0D0D0, true);
    draw.text("已有", [col_have, y], 0xFFD0D0D0, true);
    draw.text("缺失", [col_miss, y], 0xFFD0D0D0, true);
    y += 15.0;
    let first_shown = if indices.is_empty() { 0 } else { scroll + 1 };
    let last_shown = (scroll + rows).min(indices.len());
    text_line(
        draw,
        &format!(
            "{} · {} 种材料 · 共需 {} · 已有 {}（含已搭 {}）· 显示 {}-{}（上下滑动查看剩余）",
            model.name,
            mat.rows.len(),
            total_need,
            total_have,
            total_built,
            first_shown,
            last_shown
        ),
        0xFFA8A8A8,
        x,
        col_w,
        &mut y,
    );

    // 记录列表可滑动区域
    let list_top = y;
    let list_h = rows as f32 * row_h;
    *lock(&MAT_RECT) = [x, list_top, col_w, list_h];

    for (row_offset, &idx) in indices.iter().enumerate().skip(scroll).take(rows) {
        let row = &mat.rows[idx];
        let rect = [x, y, col_w, row_h - 2.0];
        draw.fill(rect, if row_offset % 2 == 0 { 0x28FFFFFF } else { 0x14FFFFFF });
        let key = crate::hud::resolve_key_pub(host, &row.item);
        if let Some(key) = key {
            let _ = draw.item(key, [x + 4.0, y + 4.0], 11.0);
        }
        let name = crate::hud::local_name_pub(host, key, &row.item, &row.label);
        let mut display = name;
        if !row.replacement.is_empty() {
            let rkey = crate::hud::resolve_key_pub(host, &row.replacement);
            let rname = crate::hud::local_name_pub(host, rkey, &row.replacement, &row.replacement);
            display = if row.ignored {
                format!("{display}（已忽略）")
            } else {
                format!("{display} → {rname}")
            };
        } else if row.ignored {
            display = format!("{display}（已忽略）");
        }
        let name_room = btn_rep - col_item - 6.0;
        let shown = cut(draw, &display, name_room.max(20.0));
        draw.text(&shown, [col_item, y + 4.0], if row.ignored { 0xFF888888 } else { 0xFFFFFFFF }, true);
        draw.text(&row.need.to_string(), [col_need, y + 4.0], 0xFFFFFFFF, true);
        draw.text(&row.have.to_string(), [col_have, y + 4.0], 0xFF7FD4FF, true);
        let missing = if row.ignored { 0 } else { (row.need - row.have).max(0) };
        draw.text(&missing.to_string(), [col_miss, y + 4.0], if missing > 0 { 0xFFFF7070 } else { 0xFF6BE58C }, true);

        let rep_rect = [btn_rep, y, btn_w, row_h - 2.0];
        let rep_label = if row.replacement.is_empty() { "替换" } else { "改回" };
        let _ = draw.widget_button(rep_rect, &Text::literal(rep_label), true, hover(rep_rect));
        hits.push((Target::MatReplace(idx), rep_rect));
        let ign_rect = [btn_ign, y, btn_w, row_h - 2.0];
        let ign_label = if row.ignored { "恢复" } else { "忽略" };
        let _ = draw.widget_button(ign_rect, &Text::literal(ign_label), true, hover(ign_rect));
        hits.push((Target::MatIgnore(idx), ign_rect));
        y += row_h;
    }
    if indices.is_empty() {
        draw.text("没有缺失材料了（已隐藏不缺项）", [x + 6.0, list_top + 4.0], 0xFF6BE58C, true);
    }
    // 右侧细滚动条
    if indices.len() > rows {
        let track_x = x + col_w + 3.0;
        draw.fill([track_x, list_top, 3.0, list_h], 0x40FFFFFF);
        let thumb_h = (list_h * rows as f32 / indices.len() as f32).max(12.0);
        let thumb_y = list_top + (list_h - thumb_h) * scroll as f32 / max_scroll.max(1) as f32;
        draw.fill([track_x, thumb_y, 3.0, thumb_h], 0xFF7FD4FF);
        // 靠右放两个滚动按钮，点一下翻一行
        let btn = [track_x - 1.0, list_top + list_h - 40.0, 14.0, 16.0];
        let up = [track_x - 1.0, list_top, 14.0, 16.0];
        let _ = draw.widget_button(up, &Text::literal("▲"), true, hover(up));
        hits.push((Target::MatPage(-1), up));
        let _ = draw.widget_button(btn, &Text::literal("▼"), true, hover(btn));
        hits.push((Target::MatPage(1), btn));
    }

    draw_buttons(
        draw,
        x,
        height - 56.0,
        col_w,
        &[(Target::Back, "返回主菜单".to_string())],
        hits,
    );
    if let Some((text, _bad)) = lock(&STATUS).clone().filter(|(t, _)| !t.is_empty()) {
        let fitted = cut(draw, &text, col_w);
        draw.text(&fitted, [x, height - 24.0], 0xFF7FD4FF, true);
    }
}

/// 替换目标方块：从候选列表里选一个替换方块
fn draw_replace(host: &dyn ClientHost, draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "替换材料", "返回材料清单", hits);
    let x = (width * 0.08).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 40.0;
    let target = ui.replace_target.clone();
    let mat = lock(&MAT_LIST).clone();
    let Some(mat) = mat else {
        text_line(draw, "材料清单还没读取完", 0xFFA8A8A8, x, col_w, &mut y);
        *lock(&MAT_RECT) = [0.0; 4];
        return;
    };
    let orig = mat.rows.iter().find(|r| r.item == target);
    let orig_name = orig
        .map(|row| {
            let key = crate::hud::resolve_key_pub(host, &row.item);
            crate::hud::local_name_pub(host, key, &row.item, &row.label)
        })
        .unwrap_or_else(|| target.clone());
    text_line(draw, &format!("把「{orig_name}」替换成："), 0xFFFFFFFF, x, col_w, &mut y);
    let cur = orig.map(|r| r.replacement.clone()).unwrap_or_default();
    let clear = [x, y, col_w, 22.0];
    let _ = draw.widget_button(clear, &Text::literal("恢复原方块（取消替换）"), true, hover(clear));
    hits.push((Target::ReplaceClear, clear));
    y += 30.0;

    let row_h = 23.0;
    let rows = (((height - y - 38.0) / row_h).floor() as usize).clamp(4, 12);
    *lock(&MAT_VISIBLE_ROWS) = rows;
    let max_scroll = mat.candidates.len().saturating_sub(rows);
    let scroll = (*lock(&MAT_SCROLL)).min(max_scroll);
    *lock(&MAT_SCROLL) = scroll;
    text_line(
        draw,
        &format!(
            "候选方块（{}-{} / 共 {} 个，上下滑动查看）",
            if mat.candidates.is_empty() { 0 } else { scroll + 1 },
            (scroll + rows).min(mat.candidates.len()),
            mat.candidates.len()
        ),
        0xFFA8A8A8,
        x,
        col_w,
        &mut y,
    );
    let list_top = y;
    let list_h = rows as f32 * row_h;
    *lock(&MAT_RECT) = [x, list_top, col_w, list_h];
    for (idx, cand) in mat.candidates.iter().enumerate().skip(scroll).take(rows) {
        let key = crate::hud::resolve_key_pub(host, &cand.item);
        let name = crate::hud::local_name_pub(host, key, &cand.item, &cand.label);
        let label = if cand.item == cur {
            format!("  ✓ {name}（当前替换）")
        } else if cand.have > 0 {
            format!("  {name}（背包/箱子有 {}）", cand.have)
        } else {
            format!("  {name}")
        };
        let rect = [x, y, col_w, row_h - 2.0];
        let _ = draw.widget_button(rect, &Text::literal(label.as_str()), true, hover(rect));
        if let Some(key) = key {
            let _ = draw.item(key, [x + 4.0, y + 4.0], 12.0);
        }
        hits.push((Target::ReplacePick(idx), rect));
        y += row_h;
    }
    if mat.candidates.len() > rows {
        let track_x = x + col_w + 3.0;
        draw.fill([track_x, list_top, 3.0, list_h], 0x40FFFFFF);
        let thumb_h = (list_h * rows as f32 / mat.candidates.len() as f32).max(12.0);
        let thumb_y = list_top + (list_h - thumb_h) * scroll as f32 / max_scroll.max(1) as f32;
        draw.fill([track_x, thumb_y, 3.0, thumb_h], 0xFF7FD4FF);
    }
}

fn draw_layer(host: &dyn ClientHost, draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "分层搭建", if ui.layer_from_config{"返回配置"}else{"返回主菜单"}, hits);
    let x = (width * 0.08).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 42.0;
    let model = lock(&MODEL).clone();
    let Some(model) = model else {
        text_line(draw, "还没加载蓝图：先返回主菜单点「加载蓝图」", 0xFFA8A8A8, x, col_w, &mut y);
        return;
    };
    let slice=ui.slice(&model);
    text_line(draw,&format!("{} · {}",model.name,ui.range_name(&model)),0xFFFFFFFF,x,col_w,&mut y);
    draw_buttons(draw,x,y,col_w,&[
        (Target::Button(Btn::Whole),format!("模式：{}",ui.mode_name())),
        (Target::Button(Btn::LayerAxis),format!("轴：{}",["X","Y","Z"][ui.layer_axis])),
    ],hits); y+=30.;
    let mut bounds=vec![(Target::Button(Btn::Prev),"起点 −".into()),(Target::Button(Btn::Next),"起点 +".into())];
    if ui.layer_mode==LayerMode::Range{
        bounds.push((Target::Button(Btn::LayerEnd(-1)),"终点 −".into()));
        bounds.push((Target::Button(Btn::LayerEnd(1)),"终点 +".into()));
    }
    draw_buttons(draw,x,y,col_w,&bounds,hits);y+=30.;
    let auto=if !ui.single_y(){"自动升层：仅Y轴单层"}else if ui.auto_layer{"自动升层：开"}else{"自动升层：关"};
    draw_buttons(draw,x,y,col_w,&[(Target::Button(Btn::AutoLayer),auto.into())],hits);y+=29.;
    if y+15.<height{
        let axis=ui.layer_axis;
        let pos=lock(&ORIGIN).map(|o|format!(" · 世界坐标 {}–{}",o[axis]+slice.min as i32,o[axis]+slice.max as i32)).unwrap_or_default();
        text_line(draw,&format!("局部范围 {}–{}{}",slice.min+1,slice.max+1,pos),0xFFA8A8A8,x,col_w,&mut y);
    }
    if y+15.<height{text_line(draw,"渲染与简易放置共用范围；超16384格或简化层请手动翻层。",0xFFA8A8A8,x,col_w,&mut y);}
    let _=host;
}

fn draw_auto(draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "自动放置", "返回主菜单", hits);
    let x = (width * 0.035).clamp(4.,12.);
    let col_w = ((width*0.56).min(430.)-2.*x).max(1.);
    let mut y = 42.0;
    let model = lock(&MODEL).clone();
    let origin = *lock(&ORIGIN);
    let step = *lock(&STEP);
    let Some(model) = model else {
        text_line(draw, "还没加载蓝图：先返回主菜单点「加载蓝图」", 0xFFA8A8A8, x, col_w, &mut y);
        return;
    };
    let mode=ui.range_name(&model);
    text_line(
        draw,
        &format!("{} · 放置范围：{}", model.name, mode),
        0xFFFFFFFF,
        x,
        col_w,
        &mut y,
    );
    text_line(
        draw,
        &match origin {
            Some(o) => format!("落点 X {} Y {} Z {} · 步长 {} 格", o[0], o[1], o[2], step),
            None => format!("落点未设定（默认身前空地）· 步长 {step} 格"),
        },
        0xFFA8A8A8,
        x,
        col_w,
        &mut y,
    );
    if let Some((text, bad)) = lock(&STATUS).clone().filter(|(t, _)| !t.is_empty()) {
        text_line(draw, &text, if bad { 0xFFFF8080 } else { 0xFF7FD4FF }, x, col_w, &mut y);
    }
    y += 6.0;
    draw_buttons(draw,x,y,col_w,&[
        (Target::Button(Btn::Whole),ui.mode_name().into()),
        (Target::AutoPlaceToggle,if ui.auto_place{"自动放置：开".into()}else{"自动放置：关".into()}),
    ],hits);
    y += 32.;
    draw_buttons(draw,x,y,col_w,&[
        (Target::AutoUseMode,if ui.auto_use_hold{"按键模式".into()}else{"注视模式".into()}),
        (Target::AutoStart,"开启并返回".into()),
    ],hits);
    y += 32.;
    if y+20.<height{
        draw_buttons(draw,x,y,col_w,&[(Target::PlacementRestriction,format!("放置限制：{}",if ui.placement_restriction{"开"}else{"关"}))],hits);y+=28.;
    }
    if y+13. < height{
        text_line(draw,if ui.auto_use_hold{"简易放置：按住实际使用键瞄准虚影，从真实背包选择对应方块。"}else{"扩展模式：手持方块注视或靠近准星虚影即可放置。"},0xFFA8A8A8,x,col_w,&mut y);
    }
    text_line(
        draw,
        "简易放置与渲染范围关联；一键搭建不受当前渲染层限制。",
        0xFFFFC080,
        x,
        col_w,
        &mut y,
    );
}

fn draw_save(host: &dyn ClientHost, draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    let _ = host;
    screen_title(draw, width, "保存当前建筑为投影", "返回主菜单", hits);
    let x = (width * 0.05).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 42.0;
    let next_step = if ui.save_p1.is_none() {
        1
    } else if ui.save_p2.is_none() {
        2
    } else if ui.save_p3.is_none() {
        3
    } else {
        4
    };
    let confirmed = ui.save_p1.is_some() as u8 + ui.save_p2.is_some() as u8 + ui.save_p3.is_some() as u8;
    let guide = match next_step {
        1 => "第 1 步：准星对准建筑底角方块，点「① 确认第1点」",
        2 => "第 2 步：准星对准对角底角方块，点「② 确认大小」",
        3 => "第 3 步：准星对准建筑最高处方块，点「③ 确认高度」",
        _ => "3 个点已确认：检查虚线框范围，点「保存为投影文件」",
    };
    text_line(draw, guide, if next_step == 4 { 0xFF6BE58C } else { 0xFFFFFFFF }, x, col_w, &mut y);
    text_line(
        draw,
        &format!("已确认 {confirmed}/3 个点（返回主菜单移动位置后仍保留）"),
        0xFFA8A8A8,
        x,
        col_w,
        &mut y,
    );
    if let Some((text, bad)) = lock(&STATUS).clone().filter(|(t, _)| !t.is_empty()) {
        text_line(draw, &text, if bad { 0xFFFF8080 } else { 0xFF7FD4FF }, x, col_w, &mut y);
    }
    let p = |p: Option<[i32; 3]>, label: &str| -> String {
        match p {
            Some(q) => format!("{label}  X {} Y {} Z {}", q[0], q[1], q[2]),
            None => format!("{label}  （未确认）"),
        }
    };
    y += 2.0;
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        34.0,
        &[
            (Target::SavePoint(1), p(ui.save_p1, "① 确认第1点（大小起角）")),
            (Target::SavePoint(2), p(ui.save_p2, "② 确认第2点（大小对角）")),
        ],
        hits,
    );
    y += 40.0;
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        34.0,
        &[
            (Target::SavePoint(3), p(ui.save_p3, "③ 确认第3点（高度上限）")),
            (Target::SaveReset, "重新选点".to_string()),
        ],
        hits,
    );
    y += 42.0;
    let mn = ui.save_min;
    let mx = ui.save_max;
    let valid = mn[0] <= mx[0] && mn[1] <= mx[1] && mn[2] <= mx[2];
    if valid {
        let size = [mx[0] - mn[0] + 1, mx[1] - mn[1] + 1, mx[2] - mn[2] + 1];
        text_line(
            draw,
            &format!("范围 X {}~{} · Y {}~{} · Z {}~{}", mn[0], mx[0], mn[1], mx[1], mn[2], mx[2]),
            0xFFFFFFFF,
            x,
            col_w,
            &mut y,
        );
        text_line(
            draw,
            &format!("尺寸 {} × {} × {} 格（宽X × 高Y × 深Z）", size[0], size[1], size[2]),
            0xFFA8A8A8,
            x,
            col_w,
            &mut y,
        );
    } else {
        text_line(draw, "尚未确认选区：按上面 3 步用准星取点", 0xFFA8A8A8, x, col_w, &mut y);
    }
    y += 6.0;
    let ready = next_step == 4 && valid;
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        36.0,
        &[(
            Target::SaveRun,
            if ready { "保存为投影文件".to_string() } else { "保存为投影文件（请先完成3步）".to_string() },
        )],
        hits,
    );
    let note = cut(draw, "第1、2点定水平大小 X/Z，第3点定高度 Y；黄色/青色线框就是实际保存范围。", col_w);
    draw.text(&note, [x, height - 22.0], 0xFFA8A8A8, true);
}

fn draw_files(draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "加载原理图", "返回主菜单", hits);
    let x = (width * 0.08).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 40.0;

    if let Some((text, bad)) = lock(&STATUS).clone().filter(|(t, _)| !t.is_empty()) {
        text_line(draw, &text, if bad { 0xFFFF8080 } else { 0xFF7FD4FF }, x, col_w, &mut y);
    } else if let Some((name, progress)) = lock(&PARSING).as_ref().map(|p| (p.name.clone(), p.progress.clone())) {
        text_line(draw, &format!("解析中 {name} · {progress}"), 0xFF7FD4FF, x, col_w, &mut y);
    } else {
        text_line(draw, "选一个 .litematic 投影；选中后自动返回世界显示彩色虚影", 0xFFA8A8A8, x, col_w, &mut y);
    }

    let names = files();
    let row_h = 24.0;
    let avail = height - y - 58.0;
    let rows = ((avail / row_h).floor() as usize).clamp(3, 8);
    *lock(&VISIBLE_ROWS) = rows;
    let pages = names.len().div_ceil(rows).max(1);
    let page = ui.page.min(pages - 1);
    text_line(
        draw,
        &format!("投影文件（第 {}/{} 页，共 {} 个）", page + 1, pages, names.len()),
        0xFFFFFFFF,
        x,
        col_w,
        &mut y,
    );

    let current = lock(&MODEL).as_ref().map(|model| model.name.clone());
    if names.is_empty() {
        if lock(&FILES).is_none() {
            text_line(draw, "正在读取投影目录…", 0xFFA8A8A8, x, col_w, &mut y);
        } else {
            let notes = lock(&SCAN_NOTES).clone().unwrap_or_default();
            if notes.is_empty() {
                text_line(draw, "模组数据目录 horizon-mod-data/litematic_builder/ 不存在或读不了", 0xFFE0A0A0, x, col_w, &mut y);
            } else {
                text_line(draw, "没找到 .litematic。模组看到的内容：", 0xFFE0A0A0, x, col_w, &mut y);
                for note in &notes {
                    text_line(draw, note, 0xFFA8C8FF, x, col_w, &mut y);
                }
            }
        }
    } else {
        let start = page * rows;
        for (offset, name) in names.iter().enumerate().skip(start).take(rows) {
            let rect = [x, y, col_w, 21.0];
            let selected = current.as_deref() == Some(name.as_str());
            let label = if selected {
                format!("● {name}")
            } else {
                format!("  {name}")
            };
            let _ = draw.widget_button(rect, &Text::literal(label.as_str()), true, hover(rect));
            hits.push((Target::Row(offset), rect));
            y += row_h;
        }
    }

    let pager_y = height - 36.0;
    draw_buttons(
        draw,
        x,
        pager_y,
        col_w,
        &[
            (Target::Page(-1), "‹ 上一页".to_string()),
            (Target::Page(1), "下一页 ›".to_string()),
            (Target::Refresh, "刷新列表".to_string()),
            (Target::ImportNative, "系统导入".to_string()),
        ],
        hits,
    );
}

fn draw_placement(draw: &mut dyn DrawContext, width: f32, height: f32, ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "调整投影位置", "返回主菜单", hits);
    // 左侧面板：只占屏幕不到一半，右侧留空直视世界里的彩色虚影
    let x = (MARGIN + 6.0).max(10.0);
    let col_w = (width * 0.34).clamp(260.0, 480.0).min(width - x - 12.0);
    draw.fill([0.0, 0.0, col_w + x * 2.0, height], 0x88000000);
    let mut y = 42.0;
    let model = lock(&MODEL).clone();
    let origin = *lock(&ORIGIN);
    let step = *lock(&STEP);

    let info = match &model {
        Some(model) => format!(
            "{} · {}×{}×{} · {} 格 · {}",
            model.name,
            model.size[0],
            model.size[1],
            model.size[2],
            model.total,
            ui.range_name(model)
        ),
        None => "还没加载投影：先返回主菜单点「加载蓝图」".to_string(),
    };
    text_line(draw, &info, 0xFFFFFFFF, x, col_w, &mut y);
    let pos = match origin {
        Some(o) => format!("落点 X {}  Y {}  Z {}  · 步长 {}", o[0], o[1], o[2], step),
        None => format!("落点未设定 · 步长 {step} 格"),
    };
    text_line(draw, &pos, 0xFF7FD4FF, x, col_w, &mut y);
    if let Some((text, bad)) = lock(&STATUS).clone().filter(|(t, _)| !t.is_empty()) {
        text_line(draw, &text, if bad { 0xFFFF8080 } else { 0xFFA8A8A8 }, x, col_w, &mut y);
    }
    y += 2.0;

    // 快速落点
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        28.0,
        &[
            (Target::Button(Btn::Front), "身前".to_string()),
            (Target::Button(Btn::Center), "居中".to_string()),
            (Target::Button(Btn::Aim), "准星".to_string()),
        ],
        hits,
    );
    y += 32.0;

    // 三轴大按钮：按住可连续移动
    let labels = ["X 轴", "Y 轴", "Z 轴"];
    for axis in 0..3usize {
        let (minus, plus) = match axis {
            0 => (Target::Button(Btn::MoveX(-1)), Target::Button(Btn::MoveX(1))),
            1 => (Target::Button(Btn::MoveY(-1)), Target::Button(Btn::MoveY(1))),
            _ => (Target::Button(Btn::MoveZ(-1)), Target::Button(Btn::MoveZ(1))),
        };
        draw_touch_buttons(
            draw,
            x,
            y,
            col_w,
            28.0,
            &[
                (minus, format!("{}  − {}", labels[axis], step)),
                (plus, format!("{}  ＋ {}", labels[axis], step)),
            ],
            hits,
        );
        y += 32.0;
    }

    let rot = *lock(&ROT);
    let mir = *lock(&MIRROR);
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        26.0,
        &[
            (Target::Button(Btn::Step), format!("步长:{}格", step)),
            (Target::Button(Btn::Rotate), format!("旋转:{}°", (rot & 3) * 90)),
            (Target::Button(Btn::Mirror), format!("镜像:{}", if mir { "开" } else { "关" })),
        ],
        hits,
    );
    y += 30.0;
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        26.0,
        &[
            (Target::Button(Btn::Toggle), format!("预览:{}", if ui.preview { "开" } else { "关" })),
            (Target::Button(Btn::Whole), format!("显示:{}", ui.mode_name())),
            (Target::Button(Btn::Prev), "◀ 上层".to_string()),
            (Target::Button(Btn::Next), "下层 ▶".to_string()),
        ],
        hits,
    );
    y += 30.0;
    draw_touch_buttons(
        draw,
        x,
        y,
        col_w,
        26.0,
        &[
            (Target::Button(Btn::Verify), "校验建筑".to_string()),
            (Target::Unload, "卸载当前投影".to_string()),
            (Target::Back, "返回主菜单".to_string()),
        ],
        hits,
    );
    let status_text = verify_summary();
    let hint = status_text.unwrap_or_else(|| "点三轴 −/＋ 微调落点（长按连续移动）；右侧可直接看到虚影变化。".to_string());
    let fitted = cut(draw, &hint, col_w);
    draw.text(&fitted, [x, height - 22.0], 0xFFA8A8A8, true);
}

fn verifier_kind_label(k:u8)->&'static str{match k{0=>"缺失方块",1=>"错误方块",2=>"多余方块",_=>"错误状态"}}
fn verifier_text(draw:&mut dyn DrawContext,text:&str,x:f32,y:f32,w:f32,color:u32){
    let fitted=cut(draw,text,w);draw.text(&fitted,[x,y],color,true);
}
fn verifier_layout(width:f32,height:f32)->(f32,f32,f32,f32,usize,f32){
    let safe=(width*0.56).min(430.).max(35.);
    let bh=if height<150.{12.}else if height<170.{15.}else if height<200.{16.}else{21.};
    let step=bh+3.;
    let top=33.+step+13.+3.*step+1.;
    let nav=(height-bh-4.).max(top);
    let available=(nav-top).max(0.);
    let detail=if width-safe-12.<65.&&available>=3.*step{39.}else{0.};
    let rows=((available-detail-2.).max(0.)/step).floor() as usize;
    (safe,bh,top,nav,rows,detail)
}
fn draw_verifier(draw:&mut dyn DrawContext,width:f32,height:f32,ui:&Ui,hits:&mut Vec<(Target,[f32;4])>){
    screen_title(draw,width,"原理图校验器","返回主菜单",hits);
    let (safe,bh,top,nav_y,rows,detail_lines)=verifier_layout(width,height);
    let x=6.;let w=(safe-x*2.).max(12.);
    let row_h=bh+3.;
    let guard=lock(&VERIFY);
    let current=guard.as_ref();
    draw_touch_buttons(draw,x,33.,w,bh,&[
        (Target::VerifyStart,if current.is_some(){"重新校验".into()}else{"开始校验".into()}),
        (Target::Close,"返回游戏".into()),
    ],hits);
    let mut y=33.+row_h;
    let Some(v)=current else{verifier_text(draw,"加载蓝图后开始逐格校验",x,y,w,DIM);return};
    let status=if v.done{format!("已校验 {} 格 · 未检查 {}",v.cursor,v.unchecked)}else{format!("校验中 {}/{} · 未检查 {}",v.cursor,v.volume,v.unchecked)};
    verifier_text(draw,&status,x,y,w,if v.unchecked>0{MISS}else{TEXT});y+=13.;
    let counts=[v.missing,v.wrong_block,v.extra,v.wrong_state];
    let selected_kind=v.results.kind_of(v.filter);
    let label=if v.filter==VerifyFilter::All{"✓ 全部".to_owned()}else{"全部错误".to_owned()};
    draw_touch_buttons(draw,x,y,w,bh,&[(Target::VerifyFilter(VerifyFilter::All),label),(Target::ConfigToggle(1),if ui.show_verifier{"高亮：开".into()}else{"高亮：关".into()})],hits);y+=row_h;
    for row in 0..2 {
        let list:Vec<_>=(0..2).map(|col|{
            let k=(row*2+col) as u8;
            (Target::VerifyFilter(VerifyFilter::Kind(k)),format!("{}{} {}",if selected_kind==Some(k){"✓ "}else{""},verifier_kind_label(k),counts[k as usize]))
        }).collect();
        let first=hits.len();
        draw_touch_buttons(draw,x,y,w,bh,&list,hits);
        for (target,rect) in &hits[first..]{
            if let Target::VerifyFilter(VerifyFilter::Kind(k))=target {
                let (rgb,_)=verifier_color(*k,ui.original_colors);
                draw.fill([rect[0]+1.,rect[1]+2.,2.,(rect[3]-4.).max(1.)],0xff000000|rgb);
            }
        }
        y+=row_h;
    }
    let ids=v.results.listing(v.filter);
    let right=(width-safe-12.).max(0.);
    let detail_x=safe+6.;
    let compact=right<65.;
    let list_end=(nav_y-detail_lines-2.).max(top);
    let page_size=rows.max(1);
    let last_page=ids.len().saturating_sub(1)/page_size*page_size;
    let offset=v.page.min(last_page)/page_size*page_size;
    for (row,id) in ids.iter().skip(offset).take(rows).enumerate(){
        let Some(g)=v.results.groups.get(*id as usize)else{continue};
        let expected=g.expected.strip_prefix("minecraft:").unwrap_or(&g.expected);
        let actual=g.actual.strip_prefix("minecraft:").unwrap_or(&g.actual);
        let label=format!("{}{} {}→{}",if v.filter==VerifyFilter::Pair(*id){"✓ "}else{""},g.count,expected,actual);
        let rect=[x,top+row as f32*row_h,w,bh];
        let fitted=cut(draw,&label,w-8.);
        let _=draw.widget_button(rect,&Text::literal(fitted),true,hover(rect)||v.filter==VerifyFilter::Pair(*id));
        let (rgb,_)=verifier_color(g.kind,ui.original_colors);
        draw.fill([rect[0]+1.,rect[1]+2.,2.,(rect[3]-4.).max(1.)],0xff000000|rgb);
        hits.push((Target::VerifyFilter(VerifyFilter::Pair(*id)),rect));
    }
    if rows>0&&nav_y+bh<=height {
        draw_touch_buttons(draw,x,nav_y,w,bh,&[
            (Target::VerifyPage(offset.saturating_sub(page_size)),"◀ 上页".into()),
            (Target::VerifyPage((offset+page_size).min(last_page)),format!("下页 ▶ {}/{}",offset/page_size+1,last_page/page_size+1)),
        ],hits);
    }
    let mut details=Vec::new();
    if let VerifyFilter::Pair(id)=v.filter {
        if let Some(g)=v.results.groups.get(id as usize){
            details.push(format!("{} · {} 格",verifier_kind_label(g.kind),g.count));
            details.push(format!("应为 {}",g.expected));
            details.push(format!("实为 {}",g.actual));
            if let Some(pos)=g.markers.first(){details.push(format!("例：X {} Y {} Z {}",v.origin[0].saturating_add(i32::from(pos[0])),v.origin[1].saturating_add(i32::from(pos[1])),v.origin[2].saturating_add(i32::from(pos[2]))));}
        }
    }else{details.push("点击分类或具体错误对单独高亮".into());details.push(format!("已分组 {} 类",ids.len()));}
    let overflow=match selected_kind{Some(k)=>v.results.ungrouped[k as usize],None=>v.results.ungrouped.iter().sum()};
    if overflow>0{details.push(format!("{} 格未分组（仍可按分类高亮）",overflow));}
    details.push("附近区块，最多300个高亮".into());
    if ui.layer_mode!=LayerMode::All{details.push("高亮受当前渲染层限制".into());}
    let (dx,dy,dw,max_lines)=if compact{(x,list_end,w,(detail_lines/13.)as usize)}else{(detail_x,57.,right,((height-62.)/13.).max(0.)as usize)};
    for (i,line) in details.iter().take(max_lines).enumerate(){let y=dy+i as f32*13.;if y+10.<height{verifier_text(draw,line,dx,y,dw,DIM);}}
}

fn draw_config(draw:&mut dyn DrawContext,width:f32,height:f32,ui:&Ui,hits:&mut Vec<(Target,[f32;4])>){
 screen_title(draw,width,"配置菜单","返回主菜单",hits);
 let x=(width*0.045).clamp(6.,14.);let w=(width-2.*x).max(1.);
 let labels=["通用","信息叠加","视觉","颜色","快捷键","渲染层"];
 for row in 0..2{
  let set:Vec<_>=(0..3).map(|i|{let n=row*3+i;(Target::ConfigTab(n as u8),if ui.config_tab as usize==n{format!("✓ {}",labels[n])}else{labels[n].into()})}).collect();
  draw_buttons(draw,x,38.+row as f32*26.,w,&set,hits);
 }
 let mut y=94.;
 let on=|v:bool|if v{"开"}else{"关"};
 match ui.config_tab{
  0=>{
   draw_buttons(draw,x,y,w,&[(Target::AutoPlaceToggle,format!("简易放置：{}",on(ui.auto_place))),(Target::AutoUseMode,if ui.auto_use_hold{"触发：使用键".into()}else{"触发：注视".into()})],hits);y+=28.;
   draw_buttons(draw,x,y,w,&[(Target::Button(Btn::AutoLayer),if ui.single_y(){format!("自动升层：{}",on(ui.auto_layer))}else{"自动升层：仅Y单层".into()}),(Target::PlacementRestriction,format!("放置限制：{}",on(ui.placement_restriction)))],hits);y+=28.;
   if y+14.<height{text_line(draw,"放置限制只拦截错误手动放置，不自动取材。",0xFFA8A8A8,x,w,&mut y);}
  }
  1=>{
   draw_buttons(draw,x,y,w,&[(Target::ConfigToggle(3),format!("方块信息：{}",on(ui.show_info)))],hits);y+=28.;
   draw_buttons(draw,x,y,w,&[(Target::ConfigToggle(1),format!("校验标记：{}",on(ui.show_verifier))), (Target::Button(Btn::Verify),"运行校验".into())],hits);y+=28.;
   if y+14.<height{if let Some(line)=verify_summary(){text_line(draw,&line,0xFFA8A8A8,x,w,&mut y);}}
  }
  2=>{
   draw_buttons(draw,x,y,w,&[(Target::Button(Btn::Toggle),format!("渲染：{}",on(ui.preview))),(Target::ConfigToggle(0),format!("虚影方块：{}",on(ui.show_blocks)))],hits);y+=28.;
   draw_buttons(draw,x,y,w,&[(Target::ConfigToggle(1),format!("校验叠加：{}",on(ui.show_verifier))),(Target::ConfigToggle(2),format!("边框：{}",on(ui.show_outline)))],hits);y+=28.;
   let alpha=[45,65,82][ui.alpha_slot.min(2)as usize];
   draw_buttons(draw,x,y,w,&[(Target::Button(Btn::Alpha),format!("虚影不透明度：{alpha}%"))],hits);
  }
  3=>{
   draw_buttons(draw,x,y,w,&[(Target::ConfigToggle(5),if ui.original_colors{"颜色：原版".into()}else{"颜色：高对比".into()})],hits);y+=28.;
   let colors=["缺失","错方块","多余","错状态"];
   for (i,label) in colors.into_iter().enumerate(){
    let cw=w/4.;let bx=x+i as f32*cw;let (rgb,_)=verifier_color(i as u8,ui.original_colors);
    draw.fill([bx+4.,y+3.,11.,11.],0xFF000000|rgb);
    let fitted=cut(draw,label,(cw-21.).max(1.));draw.text(&fitted,[bx+19.,y+5.],0xFFFFFFFF,true);
   }
  }
  _=>{
   for label in ["使用键：原版简易放置（按住）","鼠标滚轮：调整位置页切换层","触屏：层的起点/终点按钮","此版快捷键为固定操作说明，不支持重绑"]{
    if y+14.>height{break}text_line(draw,label,0xFFA8A8A8,x,w,&mut y);
   }
  }
 }
}

fn draw_manager(draw: &mut dyn DrawContext, width: f32, height: f32, _ui: &Ui, hits: &mut Vec<(Target, [f32; 4])>) {
    screen_title(draw, width, "原理图管理器", "返回主菜单", hits);
    let x = (width * 0.08).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 46.0;
    let model = lock(&MODEL).clone();
    if let Some(model) = &model {
        text_line(draw, &format!("已加载：{}", model.name), 0xFFFFFFFF, x, col_w, &mut y);
        text_line(
            draw,
            &format!(
                "尺寸 {}×{}×{} · 非空气 {} 格 · 虚影柱 {} 组{}",
                model.size[0],
                model.size[1],
                model.size[2],
                model.total,
                model.boxes.len(),
                if model.simplified { " · 已简化" } else { "" }
            ),
            0xFFA8A8A8,
            x,
            col_w,
            &mut y,
        );
        if let Some(origin) = *lock(&ORIGIN) {
            text_line(
                draw,
                &format!("落点 X {} Y {} Z {}", origin[0], origin[1], origin[2]),
                0xFFA8A8A8,
                x,
                col_w,
                &mut y,
            );
        }
    } else {
        text_line(draw, "当前没有已加载的投影。", 0xFFA8A8A8, x, col_w, &mut y);
    }
    y += 8.0;
    draw_buttons(
        draw,
        x,
        y,
        col_w,
        &[
            (Target::Main(MainBtn::Load), "加载原理图".to_string()),
            (Target::Unload, "卸载当前投影".to_string()),
            (Target::Main(MainBtn::PlaceList), "准星重新定位".to_string()),
        ],
        hits,
    );
}

fn draw_notice(
    draw: &mut dyn DrawContext,
    width: f32,
    height: f32,
    title: &str,
    lines: &[&str],
    hits: &mut Vec<(Target, [f32; 4])>,
) {
    screen_title(draw, width, title, "返回主菜单", hits);
    let x = (width * 0.08).max(14.0);
    let col_w = width - x * 2.0;
    let mut y = 50.0;
    for line in lines {
        text_line(draw, line, 0xFFE0E0E0, x, col_w, &mut y);
        y += 2.0;
    }
    y += 10.0;
    draw_buttons(
        draw,
        x,
        y,
        col_w,
        &[(Target::Back, "返回主菜单".to_string())],
        hits,
    );
}

fn text_line(
    draw: &mut dyn DrawContext,
    text: &str,
    color: u32,
    x: f32,
    width: f32,
    row: &mut f32,
) {
    let fitted = cut(draw, text, width - 8.0);
    draw.text(&fitted, [x + 4.0, *row], color, true);
    *row += ROW;
}

/// 触屏大按钮：固定大高度，避免手机上误触和点不中
fn draw_touch_buttons(
    draw: &mut dyn DrawContext,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    list: &[(Target, String)],
    hits: &mut Vec<(Target, [f32; 4])>,
) {
    if list.is_empty() {
        return;
    }
    let gap = 5.0;
    let n = list.len() as f32;
    let w = ((width - gap * (n - 1.0)) / n).max(12.0);
    let mut bx = x;
    for (target, label) in list {
        let rect = [bx, y, w, height];
        let _ = draw.widget_button(rect, &Text::literal(label.as_str()), true, hover(rect));
        hits.push((*target, rect));
        bx += w + gap;
    }
}

fn draw_buttons(
    draw: &mut dyn DrawContext,
    x: f32,
    y: f32,
    width: f32,
    list: &[(Target, String)],
    hits: &mut Vec<(Target, [f32; 4])>,
) {
    if list.is_empty() {
        return;
    }
    let gap = 4.0;
    let n = list.len() as f32;
    let w = ((width - gap * (n - 1.0)) / n).max(12.0);
    let mut bx = x;
    for (target, label) in list {
        let rect = [bx, y, w, BTN_H];
        let _ = draw.widget_button(rect, &Text::literal(label.as_str()), true, hover(rect));
        hits.push((*target, rect));
        bx += w + gap;
    }
}

/// 文本按可用宽度截断
fn cut(draw: &mut dyn DrawContext, text: &str, room: f32) -> String {
    if room <= 0.0 {
        return String::new();
    }
    let width = draw.text_width(text);
    if width <= room {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() || width <= 0.0 {
        return String::new();
    }
    let per_char = width / chars.len() as f32;
    let keep = ((room / per_char).floor() as usize).saturating_sub(1).max(1);
    let keep = keep.min(chars.len().saturating_sub(1));
    let mut out: String = chars[..keep].iter().collect();
    out.push('…');
    out
}

// ── 输入 ──────────────────────────────────────────────────────────────

fn inside(rect: [f32; 4], px: f32, py: f32) -> bool {
    rect[2] > 0.0
        && px >= rect[0]
        && px <= rect[0] + rect[2]
        && py >= rect[1]
        && py <= rect[1] + rect[3]
}

fn hover(rect: [f32; 4]) -> bool {
    let [px, py] = *lock(&CURSOR);
    px > 0.0 && inside(rect, px, py)
}

fn hit_target(px: f32, py: f32) -> Option<Target> {
    lock(&HITS)
        .iter()
        .find(|(_, rect)| inside(*rect, px, py))
        .map(|(target, _)| *target)
}

/// 当前材料/替换列表最多能滚多少行
fn mat_max_scroll(screen: Screen, hide_full: bool) -> usize {
    let rows = (*lock(&MAT_VISIBLE_ROWS)).max(1);
    let list = lock(&MAT_LIST);
    let Some(mat) = list.as_ref() else {
        return 0;
    };
    match screen {
        Screen::Replace => mat.candidates.len().saturating_sub(rows),
        Screen::Materials => mat
            .rows
            .iter()
            .filter(|row| !hide_full || row.ignored || row.have < row.need)
            .count()
            .saturating_sub(rows),
        _ => 0,
    }
}

fn scroll_materials(screen: Screen, hide_full: bool, delta: i32) {
    if delta == 0 {
        return;
    }
    let max = mat_max_scroll(screen, hide_full);
    let mut scroll = lock(&MAT_SCROLL);
    let next = (*scroll as i32 + delta).clamp(0, max as i32);
    *scroll = next as usize;
}

fn clear_overlay_input(){
    *lock(&RECT)=[0.0;4];lock(&HITS).clear();*lock(&PRESS)=None;*lock(&TAB_DRAG)=None;*lock(&DRAG)=None;
}
pub fn touch(host: &mut dyn ClientHost, event: &mut TouchInputEvent) -> Flow {
    if host.mod_screen().is_some()||host.observed_screen_id().is_some()||!host.playing(){clear_overlay_input();return Flow::Continue}
    let [mut width, mut height] = *lock(&SCREEN);
    if width <= 0.0 || height <= 0.0 {
        width = event.surface[0] as f32;
        height = event.surface[1] as f32;
    }
    let rect = *lock(&RECT);
    if width <= 0.0 || height <= 0.0 || rect[2] <= 0.0 {
        return Flow::Continue;
    }
    let px = event.point[0] * width;
    let py = event.point[1] * height;
    *lock(&CURSOR) = [px, py];
    let open = lock(&UI)
        .as_ref()
        .is_some_and(|ui| ui.screen != Screen::Closed);

    // 悬浮「投影」按钮拖动中：跟手移动，松手时没动过算点击
    if lock(&TAB_DRAG).as_ref().is_some_and(|d| d.id == event.id) {
        match event.phase {
            1 => {
                let [sw, sh] = *lock(&SCREEN);
                let (sw, sh) = if sw > 0.0 && sh > 0.0 {
                    (sw, sh)
                } else {
                    (event.surface[0] as f32, event.surface[1] as f32)
                };
                let mut guard = lock(&TAB_DRAG);
                if let Some(drag) = guard.as_mut() {
                    let dx = px - drag.start[0];
                    let dy = py - drag.start[1];
                    if drag.moved || dx.abs() + dy.abs() > 3.0 {
                        drag.moved = true;
                        let nx = (drag.origin[0] + dx).clamp(0.0, (sw - TAB_W).max(0.0));
                        let ny = (drag.origin[1] + dy).clamp(0.0, (sh - TAB_H).max(0.0));
                        *lock(&TAB_POS) = Some([nx, ny]);
                    }
                }
                return Flow::Cancel;
            }
            2 | 3 => {
                let drag = lock(&TAB_DRAG).take();
                if let Some(drag) = drag {
                    if drag.moved {
                        LAYOUT_DIRTY.store(true, Ordering::Relaxed);
                    } else if event.phase==2 && hit_target(px, py) == Some(Target::Tab) {
                        act(host, Target::Tab);
                    }
                }
                return Flow::Cancel;
            }
            _ => return Flow::Cancel,
        }
    }

    // 列表拖动中：按手指位移滚动行
    let dragging = lock(&DRAG).is_some_and(|d| d.id == event.id);
    if dragging {
        match event.phase {
            1 | 2 => {
                let (screen, hide_full) = lock(&UI)
                    .as_ref()
                    .map(|ui| (ui.screen, ui.hide_full))
                    .unwrap_or((Screen::Closed, false));
                let row_h = if screen == Screen::Replace { 23.0 } else { 21.0 };
                let steps = {
                    let mut guard = lock(&DRAG);
                    let mut steps = 0i32;
                    if let Some(drag) = guard.as_mut() {
                        let dy = drag.last_y - py;
                        drag.last_y = py;
                        drag.accum += dy;
                        steps = (drag.accum / row_h).trunc() as i32;
                        if steps != 0 {
                            drag.accum -= steps as f32 * row_h;
                        }
                    }
                    steps
                };
                if steps != 0 {
                    scroll_materials(screen, hide_full, steps);
                }
            }
            _ => {}
        }
        if event.phase == 2 || event.phase == 3 {
            *lock(&DRAG) = None;
        }
        return Flow::Cancel;
    }

    match event.phase {
        0 => {
            if open {
                let (screen, in_list) = {
                    let ui = lock(&UI);
                    let screen = ui.as_ref().map(|u| u.screen).unwrap_or(Screen::Closed);
                    (
                        screen,
                        matches!(screen, Screen::Materials | Screen::Replace)
                            && inside(*lock(&MAT_RECT), px, py),
                    )
                };
                if in_list && hit_target(px, py).is_none() {
                    *lock(&PRESS) = None;
                    *lock(&DRAG) = Some(DragState {
                        id: event.id,
                        last_y: py,
                        accum: 0.0,
                    });
                    return Flow::Cancel;
                }
                let _ = screen;
                *lock(&PRESS) = hit_target(px, py).map(|target| (event.id, target));
                return Flow::Cancel;
            }
            if !inside(rect, px, py) {
                return Flow::Continue;
            }
            match hit_target(px, py) {
                Some(Target::Tab) => {
                    let origin = (*lock(&TAB_POS)).unwrap_or([rect[0], rect[1]]);
                    *lock(&PRESS) = None;
                    *lock(&TAB_DRAG) = Some(TabDrag {
                        id: event.id,
                        start: [px, py],
                        origin,
                        moved: false,
                    });
                    Flow::Cancel
                }
                Some(target @ (Target::SavePoint(_)
                    | Target::PositionOpen | Target::PositionDone | Target::PositionAdvanced
                    | Target::SpiritConfirm
                    | Target::SpiritCancel
                    | Target::Button(
                        Btn::Aim | Btn::AimCorner
                        | Btn::Step
                        | Btn::Rotate
                        | Btn::Mirror
                        | Btn::MoveX(_)
                        | Btn::MoveY(_)
                        | Btn::MoveZ(_),
                    ))) => {
                    *lock(&PRESS) = Some((event.id, target));
                    Flow::Cancel
                }
                _ => Flow::Continue,
            }
        }
        1 => {
            if open || lock(&PRESS).is_some_and(|(id,_)|id==event.id) {
                Flow::Cancel
            } else {
                Flow::Continue
            }
        }
        2 | 3 => {
            let pressed={
                let mut g=lock(&PRESS);
                if g.is_some_and(|(id,_)|id==event.id){g.take()}else{None}
            };
            let Some((_, target)) = pressed else {
                return if open { Flow::Cancel } else { Flow::Continue };
            };
            let repeated={let mut g=lock(&REPEAT_HOLD);let repeated=g.is_some_and(|(t,start,last)|t==target&&last!=start);*g=None;repeated};
            if event.phase==2 && hit_target(px, py) == Some(target) && !repeated {
                act(host, target);
            }
            Flow::Cancel
        }
        _ => {
            if open || lock(&PRESS).is_some_and(|(id,_)|id==event.id) {
                Flow::Cancel
            } else {
                Flow::Continue
            }
        }
    }
}

pub fn wheel(event: &mut MouseScrollingEvent) -> Flow {
    let (screen, hide_full) = lock(&UI)
        .as_ref()
        .map(|ui| (ui.screen, ui.hide_full))
        .unwrap_or((Screen::Closed, false));
    if matches!(screen, Screen::Materials | Screen::Replace) {
        let down = event.accumulated[1] < 0;
        scroll_materials(screen, hide_full, if down { 1 } else { -1 });
        return Flow::Cancel;
    }
    let placement = matches!(screen, Screen::Placement | Screen::Layer);
    if !placement {
        return Flow::Continue;
    }
    let down = event.accumulated[1] < 0;
    step_layer(if down { -1 } else { 1 });
    Flow::Cancel
}

fn set_screen(screen: Screen) {
    let mut guard = lock(&UI);
    let ui = guard.get_or_insert_with(Ui::default);
    ui.screen = screen;
    if screen!=Screen::Closed{ui.position_edit=false;}
}

fn send_save_request(host: &mut dyn ClientHost, center: [i32; 3], size: [i32; 3]) {
    let existing = files();
    let mut name = String::new();
    for n in 1..=9999 {
        let candidate = format!("saved_{n}.litematic");
        if !existing.iter().any(|f| f == &candidate) {
            name = candidate;
            break;
        }
    }
    if name.is_empty() {
        name = "saved_build.litematic".to_string();
    }
    let req = crate::bridge::Request {
        action: 3,
        name,
        center_x: center[0],
        center_y: center[1],
        center_z: center[2],
        size_x: size[0],
        size_y: size[1],
        size_z: size[2],
        ..Default::default()
    };
    if crate::bridge::send(host, &req) {
        set_status(format!("已发送保存请求（{}×{}×{}），服务端扫描区域中…", size[0], size[1], size[2]), false);
    } else {
        set_status("没有连到同版本服务端：保存当前建筑需要服务器/单机也装本模组", true);
    }
}

fn act(host: &mut dyn ClientHost, target: Target) {
    let current_screen = lock(&UI)
        .as_ref()
        .map(|ui| ui.screen)
        .unwrap_or(Screen::Closed);
    match target {
        Target::Tab => {
            WANT_LIST.store(true, Ordering::Relaxed);
            set_screen(Screen::Main);
        }
        Target::PositionOpen=>{
            if lock(&MODEL).is_none()||position_pending(){set_status("先等蓝图加载完成",true);}
            else{open_position_editor();set_status("对准地面，选择中心或原点",false);}
        }
        Target::PositionAdvanced=>{
            if let Some(ui)=lock(&UI).as_mut(){if ui.position_edit{ui.position_advanced=!ui.position_advanced;}}
            clear_overlay_input();*lock(&REPEAT_HOLD)=None;
        }
        Target::PositionDone=>{
            if position_pending(){set_status("正在加载，请稍等",true);return;}
            if lock(&ORIGIN).is_none(){set_status("请先选定落点",true);return;}
            finish_position_editor();set_status("已确认投影位置",false);
        }
        Target::SpiritConfirm => finish_spirit(host, true),
        Target::SpiritCancel => finish_spirit(host, false),
        Target::Close => {
            set_screen(Screen::Closed);
            *lock(&PRESS) = None;
        }
        Target::Back => {
            let mut guard=lock(&UI);let ui=guard.get_or_insert_with(Ui::default);
            if ui.screen==Screen::Layer&&ui.layer_from_config{ui.layer_from_config=false;ui.screen=Screen::Config;}
            else{WANT_LIST.store(true, Ordering::Relaxed);ui.screen=Screen::Main;}
        }
        Target::ConfigTab(n)=>{
            let mut guard=lock(&UI);let ui=guard.get_or_insert_with(Ui::default);
            if n==5{ui.layer_from_config=true;ui.screen=Screen::Layer;}
            else if n<5{ui.config_tab=n;}
        }
        Target::ConfigToggle(n)=>{
            let mut guard=lock(&UI);let ui=guard.get_or_insert_with(Ui::default);
            match n{0=>{ui.show_blocks=!ui.show_blocks;clear_easy_hold();},1=>ui.show_verifier=!ui.show_verifier,2=>ui.show_outline=!ui.show_outline,3=>ui.show_info=!ui.show_info,5=>ui.original_colors=!ui.original_colors,_=>{}}
        }
        Target::VerifyStart=>start_verify(host),
        Target::VerifyFilter(filter)=>{
            let mut g=lock(&VERIFY);
            if let Some(v)=g.as_mut() {
                let valid=match filter {VerifyFilter::All=>true,VerifyFilter::Kind(k)=>k<4,VerifyFilter::Pair(i)=>v.results.groups.get(i as usize).is_some()};
                if valid {if v.results.kind_of(v.filter)!=v.results.kind_of(filter){v.page=0;}v.filter=filter;}
                if valid&&filter!=VerifyFilter::All{drop(g);if let Some(ui)=lock(&UI).as_mut(){ui.show_verifier=true;}}
            }
        }
        Target::VerifyPage(page)=>{if let Some(v)=lock(&VERIFY).as_mut(){v.page=page.min(v.results.groups.len());}}
        Target::Refresh => {
            WANT_LIST.store(true, Ordering::Relaxed);
            set_status("已刷新投影文件列表", false);
        }
        Target::ImportNative=>{
            IMPORT_REQUEST.store(true,Ordering::Relaxed);
            set_status("准备打开系统文件选择器…",false);
        }
        Target::Unload => {
            clear_local_blueprint();
            *lock(&SPIRIT) = None;
            let req = crate::bridge::Request { action: 23, ..Default::default() };
            let _ = crate::bridge::send(host, &req);
            set_status("已卸载当前投影", false);
        }
        Target::Page(direction) => page_by(direction),
        Target::Row(index) => {
            let names = files();
            let Some(name) = names.get(index).cloned() else {
                return;
            };
            if let Some(ui) = lock(&UI).as_mut() {
                ui.position_edit=false;ui.auto_place=false;
                ui.pick = index;
            }
            // Loading never starts a movement-capturing free camera.
            SPIRIT_AFTER_LOAD.store(false, Ordering::Relaxed);
            request_load(name.clone());
            // 手动搭建：只加载本地虚影，不调用服务端自动搭建；选中后直接回到世界
            set_screen(Screen::Closed);
        }
        Target::MatPage(direction) => {
            let (screen, hide_full) = lock(&UI)
                .as_ref()
                .map(|u| (u.screen, u.hide_full))
                .unwrap_or((Screen::Closed, false));
            scroll_materials(screen, hide_full, direction);
        }
        Target::MatHideFull => {
            if let Some(ui) = lock(&UI).as_mut() {
                ui.hide_full = !ui.hide_full;
                ui.mat_page = 0;
            }
            *lock(&MAT_SCROLL) = 0;
        }
        Target::MatIgnore(idx) => {
            let row = lock(&MAT_LIST).as_ref().and_then(|m| m.rows.get(idx).cloned());
            let Some(row) = row else {
                return;
            };
            let req = crate::bridge::Request {
                action: 5,
                target_state: row.item.clone(),
                ..Default::default()
            };
            if crate::bridge::send(host, &req) {
                set_status(if row.ignored { "已恢复这种材料" } else { "已忽略这种材料：搭建时跳过" }, false);
            } else {
                set_status("没有连到同版本服务端：替换/忽略需要服务端也装本模组", true);
            }
        }
        Target::MatReplace(idx) => {
            let row = lock(&MAT_LIST).as_ref().and_then(|m| m.rows.get(idx).cloned());
            let Some(row) = row else {
                return;
            };
            if let Some(ui) = lock(&UI).as_mut() {
                ui.replace_target = row.item;
                ui.mat_page = 0;
                ui.screen = Screen::Replace;
            }
            *lock(&MAT_SCROLL) = 0;
        }
        Target::ReplacePick(idx) => {
            let (target, replacement) = {
                let ui = lock(&UI).clone().unwrap_or_default();
                let cand = lock(&MAT_LIST).as_ref().and_then(|m| m.candidates.get(idx).cloned());
                match cand {
                    Some(c) => (ui.replace_target, c.item),
                    None => return,
                }
            };
            let req = crate::bridge::Request {
                action: 6,
                target_state: target,
                replacement,
                ..Default::default()
            };
            if crate::bridge::send(host, &req) {
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.mat_page = 0;
                    ui.screen = Screen::Materials;
                }
                *lock(&MAT_SCROLL) = 0;
                set_status("已设置替换：自动放置时使用替换方块", false);
            } else {
                set_status("没有连到同版本服务端：替换需要服务端也装本模组", true);
            }
        }
        Target::ReplaceClear => {
            let target = lock(&UI).as_ref().map(|u| u.replace_target.clone()).unwrap_or_default();
            let req = crate::bridge::Request {
                action: 6,
                target_state: target,
                replacement: String::new(),
                ..Default::default()
            };
            if crate::bridge::send(host, &req) {
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.mat_page = 0;
                    ui.screen = Screen::Materials;
                }
                *lock(&MAT_SCROLL) = 0;
                set_status("已恢复原方块", false);
            } else {
                set_status("没有连到同版本服务端：替换需要服务端也装本模组", true);
            }
        }
        Target::QuickBuild => {
            let Some(model) = lock(&MODEL).clone() else {
                set_status("先加载蓝图，再点一键搭建", true);
                return;
            };
            let Some(origin) = current_origin(host, &model) else {
                set_status("取不到落点，请先设置身前/居中/准星", true);
                return;
            };
            let req = crate::bridge::Request {
                action: 1,
                name: model.name.clone(),
                origin_x: origin[0],
                origin_y: origin[1],
                origin_z: origin[2],
                layer: -1,
                slow: 0,
                ..Default::default()
            };
            if crate::bridge::send(host, &req) {
                let slow_now = lock(&UI).as_ref().map(|u| u.slow).unwrap_or(false);
                set_status(
                    if slow_now { "已发送一键搭建请求：逐格慢速生成整栋蓝图" } else { "已发送一键搭建请求：服务端开始生成整栋蓝图" },
                    false,
                );
            } else {
                set_status("没有连到同版本服务端：一键搭建需要服务器/单机也装本模组", true);
            }
        }
        Target::ChestBuild => {
            let Some(model) = lock(&MODEL).clone() else {
                set_status("先加载或保存一个蓝图，再点扫描箱子一键搭建", true);
                return;
            };
            let Some(origin) = current_origin(host, &model) else {
                set_status("取不到落点，请先设置身前/居中/准星", true);
                return;
            };
            let req = crate::bridge::Request {
                action: 10,
                name: model.name.clone(),
                origin_x: origin[0],
                origin_y: origin[1],
                origin_z: origin[2],
                layer: -1,
                size_x: 16,
                ..Default::default()
            };
            if crate::bridge::send(host, &req) {
                set_status("正在检测附近 16 格内的箱子；材料够就直接开始搭建整栋蓝图…", false);
            } else {
                set_status("没有连到同版本服务端：扫描箱子搭建需要服务器/单机也装本模组", true);
            }
        }
        Target::AutoSlow => {
            if let Some(ui) = lock(&UI).as_mut() {
                ui.slow = false;
                let on = ui.slow;
                set_status(
                    if on { "已开启逐格搭建：每次只放 1 格，创造模式也可测试" } else { "已关闭逐格搭建：恢复快速整栋生成" },
                    false,
                );
            }
        }
        Target::PlacementRestriction => {
            if let Some(ui)=lock(&UI).as_mut(){
                ui.placement_restriction=!ui.placement_restriction;
                set_status(if ui.placement_restriction{"放置限制已开启：只拦截区域附近错误手动放置"}else{"放置限制已关闭"},false);
            }
        }
        Target::AutoUseMode => {
            if let Some(ui)=lock(&UI).as_mut(){
                ui.auto_use_hold=!ui.auto_use_hold;
                set_status(if ui.auto_use_hold{"原版简易放置：按住使用键"}else{"扩展注视放置"},false);
            }
        }
        Target::AutoPlaceToggle => {
            if let Some(ui) = lock(&UI).as_mut() {
                ui.auto_place = !ui.auto_place;
                let on = ui.auto_place;
                set_status(
                    if on&&!ui.show_blocks { "虚影方块已隐藏，简易放置暂不执行" } else if on { "已开启自动放置，使用当前所选触发方式" } else { "已关闭手持自动放置" },
                    false,
                );
            }
        }
        Target::AutoStart => {
            if lock(&MODEL).is_none() {
                set_status("先加载蓝图再自动放置", true);
                return;
            }
            if let Some(ui) = lock(&UI).as_mut() {
                ui.auto_place = true;
                if ui.auto_use_hold{*lock(&EASY_HOLD)=Some(false);}
                ui.screen = Screen::Closed;
            }
            set_status("已开启自动放置：回到游戏，按所选触发方式放置", false);
        }
        Target::AutoStop => {
            let req = crate::bridge::Request { action: 2, ..Default::default() };
            if crate::bridge::send(host, &req) {
                set_status("已发送停止放置请求", false);
            } else {
                set_status("没有连到同版本服务端", true);
            }
        }
        Target::SaveStep(axis, delta) => {
            if delta != 0 {
                if let Some(ui) = lock(&UI).as_mut() {
                    let slot = match axis {
                        0 => &mut ui.save_w,
                        1 => &mut ui.save_h,
                        _ => &mut ui.save_d,
                    };
                    let next = (*slot + delta * 4).clamp(4, 64);
                    *slot = next;
                }
            }
        }
        Target::SaveW | Target::SaveH | Target::SaveD => {
            let sizes = [16, 32, 48, 64];
            if let Some(ui) = lock(&UI).as_mut() {
                let slot = match target {
                    Target::SaveW => &mut ui.save_w,
                    Target::SaveH => &mut ui.save_h,
                    _ => &mut ui.save_d,
                };
                let pos = sizes.iter().position(|v| *v == *slot).unwrap_or(1);
                *slot = sizes[(pos + 1) % sizes.len()];
            }
        }
        Target::SaveAim => {
            if let Some(ui) = lock(&UI).as_mut() {
                ui.save_aim = !ui.save_aim;
            }
        }
        Target::SaveBound(axis, is_max, delta) => {
            if delta != 0
                && let Some(ui) = lock(&UI).as_mut()
            {
                let v = if is_max {
                    &mut ui.save_max
                } else {
                    &mut ui.save_min
                };
                v[axis as usize] = v[axis as usize].saturating_add(delta).clamp(-30_000_000, 30_000_000);
                let mn = ui.save_min;
                let mx = ui.save_max;
                set_status(
                    format!(
                        "范围 X {}~{} · Y {}~{} · Z {}~{}",
                        mn[0], mx[0], mn[1], mx[1], mn[2], mx[2]
                    ),
                    false,
                );
            }
        }
        Target::SaveBoundsStep => {
            if let Some(ui) = lock(&UI).as_mut() {
                ui.save_step = match ui.save_step {
                    1 => 4,
                    4 => 16,
                    _ => 1,
                };
            }
        }
        Target::SaveCornerA => match host.raycast(64.0) {
            Some(hit) => {
                let p = [hit.block_x, hit.block_y, hit.block_z];
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.save_min = p;
                    for i in 0..3 {
                        if ui.save_max[i] < p[i] {
                            ui.save_max[i] = p[i];
                        }
                    }
                }
                set_status(format!("最小角已设为 X {} Y {} Z {}", p[0], p[1], p[2]), false);
            }
            None => set_status("准星没有对着方块，请指向建筑一角", true),
        },
        Target::SaveCornerB => match host.raycast(64.0) {
            Some(hit) => {
                let p = [hit.block_x, hit.block_y, hit.block_z];
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.save_max = p;
                    for i in 0..3 {
                        if ui.save_min[i] > p[i] {
                            ui.save_min[i] = p[i];
                        }
                    }
                }
                set_status(format!("最大角已设为 X {} Y {} Z {}", p[0], p[1], p[2]), false);
            }
            None => set_status("准星没有对着方块，请指向建筑对角", true),
        },
        Target::SaveCornerRun => {
            match host.local_player().and_then(|p| p.entity().position(host)) {
                Some(pos) => {
                    let x = pos[0].floor() as i32;
                    let y = pos[1].floor() as i32;
                    let z = pos[2].floor() as i32;
                    if let Some(ui) = lock(&UI).as_mut() {
                        ui.save_min = [x - 8, y - 2, z - 8];
                        ui.save_max = [x + 7, y + 9, z + 7];
                    }
                    set_status("已按玩家周围取 16×12×16 范围，可继续用 −/＋ 微调", false);
                }
                None => set_status("取不到玩家坐标", true),
            }
        }
        Target::SavePoint(idx) => {
            let Some(hit) = host.raycast(64.0) else {
                set_status("准星没有对着方块，请先指向建筑上的目标方块", true);
                return;
            };
            let p = [hit.block_x, hit.block_y, hit.block_z];
            if let Some(ui) = lock(&UI).as_mut() {
                match idx {
                    1 => {
                        ui.save_p1 = Some(p);
                        ui.save_p2 = None;
                        ui.save_p3 = None;
                    }
                    2 => {
                        if ui.save_p1.is_none() {
                            set_status("请先确认第1点", true);
                            return;
                        }
                        ui.save_p2 = Some(p);
                        ui.save_p3 = None;
                    }
                    _ => {
                        if ui.save_p1.is_none() || ui.save_p2.is_none() {
                            set_status("请先确认第1点和第2点（大小）", true);
                            return;
                        }
                        ui.save_p3 = Some(p);
                    }
                }
                recompute_save_bounds(ui);
                ui.save_flow = true;
                let mn = ui.save_min;
                let mx = ui.save_max;
                let done = ui.save_p1.is_some() && ui.save_p2.is_some() && ui.save_p3.is_some();
                // 触屏上菜单是全屏遮罩，开着菜单没法转视角瞄准：前两点确认完先收起菜单，
                // 世界左上角会出现「记②/记③」按钮，对着下一个点一键记录
                if !done {
                    ui.screen = Screen::Closed;
                }
                set_status(
                    format!(
                        "点{}已记录 X {} Y {} Z {} · 范围 X {}~{} Y {}~{} Z {}~{}{}",
                        idx, p[0], p[1], p[2], mn[0], mx[0], mn[1], mx[1], mn[2], mx[2],
                        if done { " · 可以保存了" } else { " · 对准下一个点，点左上角「记点」" }
                    ),
                    false,
                );
            }
        }
        Target::SaveReset => {
            if let Some(ui) = lock(&UI).as_mut() {
                ui.save_p1 = None;
                ui.save_p2 = None;
                ui.save_p3 = None;
                recompute_save_bounds(ui);
            }
            set_status("已清空选点：从第1点重新开始", false);
        }
        Target::SaveRun => {
            let ui = lock(&UI).clone().unwrap_or_default();
            if ui.save_p1.is_none() || ui.save_p2.is_none() || ui.save_p3.is_none() {
                set_status("请先用准星依次确认第1点、第2点（大小）和第3点（高度）", true);
                return;
            }
            start_client_save(host, ui.save_min, ui.save_max);
        }
        Target::MainPage(page) => {
            if let Some(ui)=lock(&UI).as_mut(){ui.main_page=page.min(1);}
        }
        Target::Main(button) => match button {
            MainBtn::PlaceList => {
                // Close the opaque menu before aiming at the world.
                act(host,Target::PositionOpen);
            }
            MainBtn::Loaded => set_screen(Screen::Manager),
            MainBtn::Load => {
                WANT_LIST.store(true, Ordering::Relaxed);
                set_screen(Screen::Files);
            }
            MainBtn::UnloadBlueprint => {
                // 卸载本地投影并通知服务端清理
                clear_local_blueprint();
                let req = crate::bridge::Request { action: 23, ..Default::default() };
                let _ = crate::bridge::send(host, &req);
                let _ = leave_spirit_camera(host, true);
                set_status("已卸载当前蓝图", false);
            }
            MainBtn::Materials => {
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.mat_page = 0;
                    ui.screen = Screen::Materials;
                }
                *lock(&MAT_SCROLL) = 0;
                if let Some(model) = lock(&MODEL).as_ref().map(|m| m.name.clone()) {
                    let req = crate::bridge::Request {
                        action: 4,
                        name: model,
                        ..Default::default()
                    };
                    if crate::bridge::send(host, &req) {
                        set_status("正在读取材料清单（含已有数量）…", false);
                    } else {
                        set_status("没有连到同版本服务端：已有数量需要服务端也装本模组", true);
                    }
                }
            }
            MainBtn::Verifier => set_screen(Screen::Verifier),
            MainBtn::QuickBuild => {
                // 走和一键搭建相同的处理
                act(host, Target::QuickBuild);
            }
            MainBtn::Layer => {if let Some(ui)=lock(&UI).as_mut(){ui.layer_from_config=false;}set_screen(Screen::Layer);},
            MainBtn::Auto => set_screen(Screen::Auto),
            MainBtn::SaveWorld => {
                // 已确认的点保留：可以返回世界移动位置，再回来接着确认下一个点
                let (confirmed, bounds) = {
                    let mut guard = lock(&UI);
                    let ui = guard.get_or_insert_with(Ui::default);
                    recompute_save_bounds(ui);
                    let n = ui.save_p1.is_some() as u8 + ui.save_p2.is_some() as u8 + ui.save_p3.is_some() as u8;
                    (n, (ui.save_min, ui.save_max))
                };
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.save_flow = true;
                }
                if confirmed > 0 {
                    set_status(
                        format!(
                            "已确认 {confirmed}/3 个点 · 当前范围 X {}~{} Y {}~{} Z {}~{}",
                            bounds.0[0], bounds.1[0], bounds.0[1], bounds.1[1], bounds.0[2], bounds.1[2]
                        ),
                        false,
                    );
                } else {
                    set_status("用准星依次确认 3 个点：第1、2点定大小，第3点定高度", false);
                }
                set_screen(Screen::Save);
            }
            MainBtn::RegionEditor => set_screen(Screen::Region),
            MainBtn::SelectionBrowser => set_screen(Screen::Browser),
            MainBtn::SelectionMode => {
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.selection_advanced = !ui.selection_advanced;
                }
            }
            MainBtn::Config => set_screen(Screen::Config),
            MainBtn::Manager => set_screen(Screen::Manager),
            MainBtn::Tasks => set_screen(Screen::Tasks),
            MainBtn::ToolMode => act(host,Target::Main(MainBtn::PlaceList)),
        },
        Target::Button(button) => match button {
            Btn::Toggle => {
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.preview = !ui.preview;clear_easy_hold();
                }
            }
            Btn::Whole => {
                let has_model=lock(&MODEL).is_some();
                if let Some(ui) = lock(&UI).as_mut() {
                    let before=LayerPrefs::capture(ui);
                    ui.layer_mode=ui.layer_mode.next();
                    if ui.layer_mode==LayerMode::Range {ui.layer_end=ui.layer;}
                    if has_model{record_layer_edit(before,ui);}
                    clear_easy_hold(); *lock(&AIM_GHOST)=None;
                }
            }
            Btn::LayerAxis => {
                let has_model=lock(&MODEL).is_some();
                if let Some(ui)=lock(&UI).as_mut(){
                    let before=LayerPrefs::capture(ui);
                    ui.layer_axis=(ui.layer_axis+1)%3;
                    ui.layer=0;ui.layer_end=0;
                    if has_model{record_layer_edit(before,ui);}
                    clear_easy_hold(); *lock(&AIM_GHOST)=None;
                }
            }
            Btn::LayerEnd(delta) => {
                if let Some(model)=lock(&MODEL).clone(){
                    if let Some(ui)=lock(&UI).as_mut(){
                        if ui.layer_mode==LayerMode::Range{
                            let top=model.size[ui.layer_axis].saturating_sub(1).max(0);
                            let before=LayerPrefs::capture(ui);
                            ui.layer_end=(ui.layer_end as i32+delta).clamp(ui.layer as i32,top) as usize;
                            record_layer_edit(before,ui);
                            clear_easy_hold(); *lock(&AIM_GHOST)=None;
                        }
                    }
                }
            }
            Btn::Prev => step_layer(-1),
            Btn::Next => step_layer(1),
            Btn::AutoLayer => {
                if let Some(ui) = lock(&UI).as_mut() {
                    if !ui.single_y(){set_status("自动升层仅支持Y轴单层。",false);return;}
                    ui.auto_layer = !ui.auto_layer;
                    let on = ui.auto_layer;
                    set_status(
                        if on { "已开启自动升层：一层搭完自动往上继续" } else { "已关闭自动升层" },
                        false,
                    );
                }
            }
            Btn::Alpha => {
                if let Some(ui) = lock(&UI).as_mut() {
                    ui.alpha_slot = (ui.alpha_slot + 1) % 3;
                }
            }
            Btn::Front => match lock(&MODEL).clone() {
                Some(model) => match front_origin(host, &model) {
                    Some(origin) => {
                        *lock(&ORIGIN) = Some(origin);
                        set_status(
                            format!(
                                "落点：身前 X {} Y {} Z {}",
                                origin[0], origin[1], origin[2]
                            ),
                            false,
                        );
                    }
                    None => set_status("取不到你的坐标", true),
                },
                None => set_status("先加载一个投影", true),
            },
            Btn::Center => match lock(&MODEL).clone() {
                Some(model) => match center_origin(host, &model) {
                    Some(origin) => {
                        *lock(&ORIGIN) = Some(origin);
                        set_status(
                            format!(
                                "落点：居中 X {} Y {} Z {}",
                                origin[0], origin[1], origin[2]
                            ),
                            false,
                        );
                    }
                    None => set_status("取不到你的坐标", true),
                },
                None => set_status("先加载一个投影", true),
            },
            Btn::Aim|Btn::AimCorner => {
                if position_pending(){set_status("正在加载投影，请稍等",true);return;}
                let Some(model)=lock(&MODEL).clone()else{set_status("先加载一个投影",true);return;};
                let center=button==Btn::Aim;
                if let Some(origin)=aim_origin_mode(host,&model,center){
                    if apply_origin(&model,origin){set_status(format!("{} X{} Y{} Z{}",if center{"中心"}else{"原点"},origin[0],origin[1],origin[2]),false);}
                }else{set_status("准星未对准方块，位置未更改",true);}
            }
            Btn::Step => {
                let next = match *lock(&STEP) {
                    1 => 4,
                    4 => 16,
                    _ => 1,
                };
                *lock(&STEP) = next;
                set_status(format!("移动步长：{next} 格"), false);
            }
            Btn::MoveX(dx) => shift_origin(host, dx, 0, 0),
            Btn::MoveY(dy) => shift_origin(host, 0, dy, 0),
            Btn::MoveZ(dz) => shift_origin(host, 0, 0, dz),
            Btn::Rotate => {
                if position_pending(){return;}
                let mut r = lock(&ROT);
                *r = (*r + 1) & 3;
                drop(r);
                reapply_transform(host);
            }
            Btn::Mirror => {
                if position_pending(){return;}
                let mut m = lock(&MIRROR);
                *m = !*m;
                drop(m);
                reapply_transform(host);
            }
            Btn::Verify => {start_verify(host);set_screen(Screen::Verifier);},
        },
    }
    let _ = current_screen;
}

/// 旋转/镜像改动后：本地按新朝向重解析预览，同时通知服务端按新朝向重载蓝图。
fn reapply_transform(host: &mut dyn ClientHost) {
    if let Some(ui)=lock(&UI).as_mut(){ui.auto_place=false;}clear_easy_hold();
    *lock(&VERIFY) = None;
    let rot = *lock(&ROT);
    let mirror = *lock(&MIRROR);
    let label = format!("已设为旋转 {}° {}", (rot & 3) * 90, if mirror { "镜像" } else { "原像" });
    set_status(format!("{label}，正在重载预览…"), false);
    if let Some(model) = lock(&MODEL).clone() {
        let old_origin = *lock(&ORIGIN);
        request_load(model.name.clone());
        if let Some(origin) = old_origin {
            *lock(&PRESERVE_ORIGIN) = Some((origin, model.size));
        }
    }
    let req = crate::bridge::Request {
        action: 9,
        rot: (rot & 3) as i32,
        mirror: i32::from(mirror),
        ..Default::default()
    };
    let _ = crate::bridge::send(host, &req);
}

fn verify_summary() -> Option<String> {
    let guard = lock(&VERIFY);
    let v = guard.as_ref()?;
    let prefix = if v.done { "校验结束".to_string() }
        else {format!("校验中 {}%",v.cursor*100/v.volume.max(1))};
    Some(format!("{prefix}：缺失 {}，错方块 {}，错状态 {}，多余 {}，未检查 {}",v.missing,v.wrong_block,v.wrong_state,v.extra,v.unchecked))
}

fn start_verify(host: &dyn ClientHost) {
    let Some(model) = lock(&MODEL).clone() else {
        set_status("先加载一个投影", true);
        return;
    };
    let volume = (model.size[0].max(0) as i64) * (model.size[1].max(0) as i64) * (model.size[2].max(0) as i64);
    if volume <= 0 || volume > 600_000 || model.total > 200_000 || model.size.iter().any(|&n|n>u16::MAX as i32) {
        set_status("投影太大（超过 60 万格或 20 万非空气方块），暂不支持逐格校验", true);
        return;
    }
    let Some(origin) = current_origin(host, &model) else {
        set_status("先设置落点再校验", true);
        return;
    };
    let mut expected = HashMap::new();
    for (y, layer) in model.layers.iter().enumerate() {
        for run in layer {
            if model.palette.get(run.block as usize).map(|t| crate::is_air_state(t)).unwrap_or(true) { continue; }
            for j in 0..run.len {
                expected.insert((run.x as i32 + j as i32, y as i32, run.z as i32), run.block);
            }
        }
    }
    *lock(&VERIFY) = Some(Verify {
        expected,
        cursor: 0,
        volume: volume as usize,
        missing: 0,
        wrong_block: 0,
        wrong_state: 0,
        extra: 0,
        unchecked: 0,
        done: false,
        origin,
        results:VerifyResults::default(),
        filter:VerifyFilter::All,
        page:0,
    });
    set_status("开始校验：逐 tick 比对虚影与实际方块…", false);
}

/// 由准星确认的 3 个点计算精确 XYZ 选区：
/// p1/p2 定水平 X/Z 范围与底角高度，p3 定高度上限。
fn recompute_save_bounds(ui: &mut Ui) {
    let Some(p1) = ui.save_p1 else {
        ui.save_min = [0, 0, 0];
        ui.save_max = [-1, 0, 0];
        return;
    };
    let Some(p2) = ui.save_p2 else {
        ui.save_min = p1;
        ui.save_max = p1;
        return;
    };
    let xmin = p1[0].min(p2[0]);
    let xmax = p1[0].max(p2[0]);
    let zmin = p1[2].min(p2[2]);
    let zmax = p1[2].max(p2[2]);
    let base = p1[1].min(p2[1]);
    let Some(p3) = ui.save_p3 else {
        ui.save_min = [xmin, base, zmin];
        ui.save_max = [xmax, base, zmax];
        return;
    };
    let top = p3[1];
    ui.save_min = [xmin, base.min(top), zmin];
    ui.save_max = [xmax, base.max(top), zmax];
}

/// 启动客户端本地保存：把 [min,max] 闭区间按 X→Y→Z 顺序扫进 .litematic。
fn start_client_save(host: &mut dyn ClientHost, a: [i32; 3], b: [i32; 3]) {
    if lock(&CLIENT_SAVE).is_some() {
        set_status("上一个投影还在保存，请稍等…", true);
        return;
    }
    let min = [a[0].min(b[0]), a[1].min(b[1]), a[2].min(b[2])];
    let max = [a[0].max(b[0]), a[1].max(b[1]), a[2].max(b[2])];
    let size = [max[0] - min[0] + 1, max[1] - min[1] + 1, max[2] - min[2] + 1];
    if size.iter().any(|v| *v < 1 || *v > 512) {
        set_status(format!("选区尺寸 {}×{}×{} 不合法（每轴最多 512 格）", size[0], size[1], size[2]), true);
        return;
    }
    let total_i64 = size[0] as i64 * size[1] as i64 * size[2] as i64;
    if total_i64 > 8_000_000 {
        set_status("选区太大（最多 800 万格，可把选区拉小一点）", true);
        return;
    }
    let total = total_i64 as usize;
    let existing = list_files(host);
    let mut name = String::new();
    for n in 1..=9999 {
        let candidate = format!("saved_{n}.litematic");
        if !existing.iter().any(|f| f == &candidate) {
            name = candidate;
            break;
        }
    }
    if name.is_empty() {
        name = "saved_build.litematic".to_string();
    }
    *lock(&CLIENT_SAVE) = Some(ClientSaveJob {
        name,
        min,
        size,
        cursor: 0,
        total,
        palette: Vec::new(),
        grid: vec![0u16; total],
        state_cache: HashMap::new(),
        ticks: 0,
    });
    set_status(
        format!(
            "开始保存：X {}~{} · Y {}~{} · Z {}~{}（{}×{}×{}，{} 格）",
            min[0], max[0], min[1], max[1], min[2], max[2], size[0], size[1], size[2], total
        ),
        false,
    );
}

fn client_save_tick(host: &dyn ClientHost) {
    const PER_TICK: usize = 8192;
    let mut job = {
        let mut guard = lock(&CLIENT_SAVE);
        match guard.take() {
            Some(job) => job,
            None => return,
        }
    };
    let Some(level) = host.local_player().and_then(|p| p.entity().level(host)) else {
        set_status("取不到当前维度，保存失败", true);
        return;
    };
    let sx = job.size[0] as usize;
    let sz = job.size[2] as usize;
    let mut done = 0usize;
    while job.cursor < job.total && done < PER_TICK {
        let idx = job.cursor;
        let lx = (idx % sx) as i32;
        let rem = idx / sx;
        let lz = (rem % sz) as i32;
        let ly = (rem / sz) as i32;
        let pos = [job.min[0] + lx, job.min[1] + ly, job.min[2] + lz];
        let entry = match level.block_state(host, pos) {
            Some(st) => {
                if let Some(index) = job.state_cache.get(&st).copied() {
                    index
                } else {
                    let text = host
                        .block_state_string(st)
                        .unwrap_or_else(|| "minecraft:air".to_string());
                    let index = match job.palette.iter().position(|s| *s == text) {
                        Some(index) => index as u16,
                        None => {
                            if job.palette.len() >= 65534 {
                                set_status("方块种类太多，超出单区域上限", true);
                                return;
                            }
                            job.palette.push(text);
                            (job.palette.len() - 1) as u16
                        }
                    };
                    job.state_cache.insert(st, index);
                    index
                }
            }
            None => {
                // 区块未加载时记空气，避免整栋保存失败
                match job.palette.iter().position(|s| s == "minecraft:air") {
                    Some(index) => index as u16,
                    None => {
                        job.palette.push("minecraft:air".to_string());
                        (job.palette.len() - 1) as u16
                    }
                }
            }
        };
        job.grid[idx] = entry;
        job.cursor += 1;
        done += 1;
    }
    job.ticks += 1;
    if job.cursor < job.total {
        let percent = job.cursor * 100 / job.total.max(1);
        if job.ticks % 10 == 0 {
            set_status(format!("正在扫描建筑并保存投影… {percent}%"), false);
        }
        *lock(&CLIENT_SAVE) = Some(job);
        return;
    }
    let bytes = crate::litematic_write::build_litematic(
        &job.name,
        host.server_data_version(),
        job.size,
        &job.palette,
        &job.grid,
    );
    let relative = format!("{DATA_DIR}/{}", job.name);
    let result = match ConfigPath::new(&relative) {
        Ok(path) => host.data_files().write(&path, &bytes).map_err(|e| format!("{e:?}")),
        Err(e) => Err(format!("{e:?}")),
    };
    match result {
        Ok(()) => {
            WANT_LIST.store(true, Ordering::Relaxed);
            let max = [
                job.min[0] + job.size[0] - 1,
                job.min[1] + job.size[1] - 1,
                job.min[2] + job.size[2] - 1,
            ];
            set_status(
                format!(
                    "已保存 {}（{}×{}×{} 格）· X {}~{} Y {}~{} Z {}~{}",
                    job.name,
                    job.size[0], job.size[1], job.size[2],
                    job.min[0], max[0], job.min[1], max[1], job.min[2], max[2]
                ),
                false,
            );
        }
        Err(err) => set_status(format!("写入投影文件失败：{err}"), true),
    }
}

/// 每个客户端 tick 扫描一小批格，避免占满单次 100ms 预算。
fn verify_tick(host: &dyn ClientHost) {
    let mut guard = lock(&VERIFY);
    let Some(v) = guard.as_mut() else { return };
    if v.done { return; }
    let Some(model) = lock(&MODEL).clone() else { *guard = None; return; };
    let Some(origin) = *lock(&ORIGIN) else { return; };
    if origin!=v.origin{*guard=None;return}
    let Some(player) = host.local_player() else { return };
    let Some(level) = player.entity().level(host) else { return };
    let sx = model.size[0].max(1) as usize;
    let sy = model.size[1].max(1) as usize;
    let sz = model.size[2].max(1) as usize;
    let budget = 96usize;
    let end = (v.cursor + budget).min(v.volume);
    while v.cursor < end {
        let i = v.cursor;
        v.cursor += 1;
        let lx = (i % sx) as i32;
        let rest = i / sx;
        let lz = (rest % sz) as i32;
        let ly = (rest / sz) as i32;
        let pos = [origin[0] + lx, origin[1] + ly, origin[2] + lz];
        if !level.is_loaded(host,pos) {v.unchecked+=1;continue;}
        let Some(actual) = level.block_state(host, pos) else {v.unchecked+=1;continue;};
        let actual_name = actual.block().id(host);
        let actual_air = actual_name == "minecraft:air" || actual_name == "minecraft:cave_air" || actual_name == "minecraft:void_air";
        match v.expected.get(&(lx, ly, lz)).copied() {
            Some(block) => {
                let want = model.palette.get(block as usize).map(String::as_str).unwrap_or("");
                let expected = host.block_state_id(want);
                if expected.is_none(){v.unchecked+=1;continue;}
                let expected=expected.unwrap();
                if let Some(kind)=verification_kind(actual,expected,actual.block(),expected.block(),actual_air){
                    match kind{0=>v.missing+=1,3=>v.wrong_state+=1,_=>v.wrong_block+=1}
                    let actual_text=if actual_air{Some("minecraft:air".to_owned())}else{host.block_state_string(actual)};
                    v.results.record(kind,[lx as u16,ly as u16,lz as u16],want,actual_text.as_deref());
                }

            }
            None => {
                if !actual_air {
                    v.extra += 1;
                    let actual_text=host.block_state_string(actual);
                    v.results.record(2,[lx as u16,ly as u16,lz as u16],"minecraft:air",actual_text.as_deref());
                }
            }
        }
    }
    if v.cursor >= v.volume {
        v.done = true;
        let msg=format!("校验结束：缺失 {}，错方块 {}，错状态 {}，多余 {}，未检查 {}",v.missing,v.wrong_block,v.wrong_state,v.extra,v.unchecked);
        let incomplete = v.unchecked>0;
        drop(guard);
        set_status(msg,incomplete);
    }
}

fn shift_origin(host: &dyn ClientHost, dx: i32, dy: i32, dz: i32) {
    if position_pending(){return;}
    let Some(model) = lock(&MODEL).clone() else {
        set_status("先加载一个投影", true);
        return;
    };
    let Some(origin) = current_origin(host, &model) else {
        set_status("取不到你的坐标", true);
        return;
    };
    let step = *lock(&STEP);
    let Some(origin)=moved_origin(origin,[dx,dy,dz],step)else{set_status("投影位置超出范围",true);return;};
    if !apply_origin(&model,origin){return;}
    set_status(
        format!("落点：X {} Y {} Z {}", origin[0], origin[1], origin[2]),
        false,
    );
}

fn page_by(direction: i32) {
    let names = files();
    let rows = (*lock(&VISIBLE_ROWS)).max(1);
    let pages = names.len().div_ceil(rows).max(1) as i32;
    if let Some(ui) = lock(&UI).as_mut() {
        let page = ui.page as i32 + direction;
        ui.page = page.clamp(0, pages - 1) as usize;
    }
}

/// 上下翻一层（跳过空层）
fn step_layer(direction: i32) {
    let model = lock(&MODEL).clone();
    let Some(model) = model else {
        return;
    };
    let mut cached = lock(&UI);
    let Some(ui) = cached.as_mut() else {
        return;
    };
    let top=model.size[ui.layer_axis].saturating_sub(1).max(0);
    let next=(ui.layer as i32+direction).clamp(0,top) as usize;
    let before=LayerPrefs::capture(ui);
    ui.layer=if ui.layer_mode==LayerMode::Range{next.min(ui.layer_end)}else{next};
    record_layer_edit(before,ui);
    clear_easy_hold(); *lock(&AIM_GHOST)=None;
}

/// 客户端 tick 里的解析推进（供钩子调用）
pub fn tick_hook(host: &mut dyn ClientHost, _event: &mut ClientTickPostEvent) {
    tick(host);
}

#[cfg(test)]
#[test]
fn render_ranges_share_inclusive_axis_boundaries(){
    let size=[8,6,9];
    for axis in 0..3 {
        let top=(size[axis]-1) as usize;
        for (mode,a,b,lo,hi) in [(LayerMode::All,2,3,0,top),(LayerMode::Single,2,4,2,2),(LayerMode::Above,2,3,2,top),(LayerMode::Below,2,3,0,2),(LayerMode::Range,4,2,2,4),(LayerMode::Range,100,100,top,top)]{
            let slice=RenderSlice::new(size,axis,mode,a,b);
            assert_eq!((slice.min,slice.max),(lo,hi));
            for y in 0..6 {for z in 0..9 {
                let selected: Vec<_>=(0..8).filter(|&x|slice.contains(x,y,z)).collect();
                let run:Vec<_>=slice.allowed_run(0,y,z as u16,8).map(|(a,b)|(a as usize..b as usize).collect()).unwrap_or_default();
                assert_eq!(selected,run);
                let b=GhostBox{x:0,z:z as u16,len:8,y0:y as u16,y1:y as u16+1,block:0};
                let clipped:Vec<_>=slice.clip_box(&b).map(|b|(b.x as usize..b.x as usize+b.len as usize).collect()).unwrap_or_default();
                assert_eq!(selected,clipped);
            }}
        }
    }
}

#[cfg(test)]
#[test]
fn textured_selection_counts_only_clipped_runs(){
    let layers=vec![vec![Run{x:2,z:1,len:5,block:0},Run{x:0,z:2,len:3,block:0}];4];
    let model=Model{name:"fixture".into(),size:[8,4,4],region_boxes:Some(vec![([0,0,0],[7,3,3])]),boxes:build_boxes(&layers),layers,colors:vec![0],palette_models:vec![Some(0)],first:0,last:3,total:32,simplified:false,materials:vec![],palette:vec!["minecraft:stone".into()],box_cols:HashMap::new()};
    for (axis,mode,a,b) in [(0,LayerMode::Range,3,5),(1,LayerMode::Above,2,0),(2,LayerMode::Below,1,0),(0,LayerMode::Single,0,0)]{
        let slice=RenderSlice::new(model.size,axis,mode,a,b);
        let want: BTreeSet<_>=model.layers.iter().enumerate().flat_map(|(y,rs)|rs.iter().flat_map(move |r|(r.x..r.x+r.len).map(move |x|(x,y as u16,r.z)))).filter(|&(x,y,z)|slice.contains(x as usize,y as usize,z as usize)).collect();
        let result=compute_preview_selection(&model,[10,20,30],[10.,20.,30.],slice,0,[0,0,0]);
        let actual:BTreeSet<_>=result.groups.iter().flat_map(|(_,cells)|cells.iter().map(|&(x,y,z,_)|(x,y,z))).collect();
        assert_eq!(actual,want);assert_eq!(result.available,want.len() as u64);assert_eq!(result.shown,want.len());
    }
}

#[cfg(test)]
#[test]
fn original_config_preferences_roundtrip_without_arming_placement(){
 let mut src=Ui::default();src.show_blocks=false;src.show_outline=false;src.show_info=false;src.alpha_slot=2;src.auto_layer=false;src.auto_use_hold=false;src.original_colors=false;src.auto_place=true;src.placement_restriction=true;
 let bytes=view_prefs(&src);let mut next=Ui::default();assert!(apply_view_prefs(&mut next,&bytes));assert_eq!(view_prefs(&next),bytes);assert!(!next.auto_place);
 // Existing settings may retain the removed HUD's enabled bit. Ignore it.
 let mut formerly_enabled=bytes;formerly_enabled[4]|=16;assert!(apply_view_prefs(&mut next,&formerly_enabled));assert_eq!(view_prefs(&next),bytes);
 let mut invalid=bytes;invalid[3]=b'1';assert!(!apply_view_prefs(&mut next,&invalid));assert_eq!(view_prefs(&next),bytes);
 let mut legacy=bytes;legacy[3]=b'1';legacy[4]&=127;assert!(apply_view_prefs(&mut next,&legacy));assert!(!next.placement_restriction);
 assert!(!apply_view_prefs(&mut next,&bytes[..6]));
 assert_eq!(verifier_color(0,true),(0x33B3E6,0x2C));
 assert_eq!(verifier_color(1,true),(0xFF3333,0x4C));
 assert_eq!(verifier_color(2,true),(0xFF4CE6,0x4C));
 assert_eq!(verifier_color(3,true),(0xFF9010,0x4C));
}

#[cfg(test)]
#[test]fn verifier_page_fits_touch_layout_and_far_errors_remain_indexed(){
 for (w,h) in [(240.,160.),(320.,180.),(400.,224.),(640.,360.)]{
  let (safe,bh,top,nav,rows,_)=verifier_layout(w,h);
  assert!(safe<=w*0.56+0.001&&rows>=1&&nav+bh<=h&&top+rows as f32*(bh+3.)<=nav);
 }
 let mut a=VerifyMarkers::default();
 for i in 0..900u16{a.add([i%32,i/32,0]);}
 a.add([1000,5,4]);let slice=RenderSlice::new([1024,32,16],1,LayerMode::Single,5,5);
 assert_eq!(a.nearby([0;3],[1000.,5.,4.],slice,300),vec![[1000,5,4]]);
}
#[cfg(test)]
#[test]fn verifier_filters_exact_pairs_and_keeps_rare_categories(){
 let mut v=VerifyResults::default();
 for x in 0..400u16{v.record(0,[x%32,x/32,0],"minecraft:stone",Some("minecraft:air"));}
 v.record(3,[5,1,2],"minecraft:stairs[facing=north]",Some("minecraft:stairs[facing=east]"));
 v.record(3,[6,1,2],"minecraft:stairs[facing=north]",Some("minecraft:stairs[facing=west]"));
 v.record(2,[7,1,2],"minecraft:air",Some("minecraft:dirt"));
 let slice=RenderSlice::new([32,16,16],1,LayerMode::All,0,0);
 let all=v.markers(VerifyFilter::All,[0;3],[0.;3],slice);
 assert_eq!(all.len(),300);assert!(all.iter().any(|(p,k)|*k==3&&*p==[5,1,2]));assert!(all.iter().any(|(_,k)|*k==2));
 assert_eq!(v.markers(VerifyFilter::Pair(1),[0;3],[0.;3],slice),vec![([5,1,2],3)]);
 assert_eq!(v.listing(VerifyFilter::Kind(3)),vec![1,2]);
 assert_eq!(v.markers(VerifyFilter::Kind(3),[0;3],[0.;3],slice).len(),2);
 let clipped=RenderSlice::new([32,16,16],1,LayerMode::Single,2,2);assert!(v.markers(VerifyFilter::Kind(3),[0;3],[0.;3],clipped).is_empty());
 let mut z=VerifyResults::default();
 for i in 0..(VERIFY_GROUPS_PER_KIND+2){z.record(1,[i as u16,0,0],&format!("want{i}"),Some("same"));}
 z.record(1,[0,1,0],"unknown",None);assert_eq!(z.groups.len(),VERIFY_GROUPS_PER_KIND);assert_eq!(z.ungrouped[1],3);
 assert_eq!(z.categories[1].buckets.values().map(Vec::len).sum::<usize>(),VERIFY_GROUPS_PER_KIND+3);
}
#[cfg(test)]
#[test]fn verifier_distinguishes_wrong_block_and_wrong_state(){
 assert_eq!(verification_kind(("stairs","north"),("stairs","north"),"stairs","stairs",false),None);
 assert_eq!(verification_kind(("stairs","east"),("stairs","north"),"stairs","stairs",false),Some(3));
 assert_eq!(verification_kind(("stone",""),("stairs","north"),"stone","stairs",false),Some(1));
 assert_eq!(verification_kind(("air",""),("stairs","north"),"air","stairs",true),Some(0));
}

#[cfg(test)]
#[test]
fn dimension_layer_ranges_roundtrip_and_reject_wrong_scope(){
    let a=layer_scope_key(Some("same-name-a"),None,"minecraft:overworld").unwrap();
    let b=layer_scope_key(Some("same-name-b"),None,"minecraft:overworld").unwrap();
    let nether=layer_scope_key(Some("same-name-a"),None,"minecraft:the_nether").unwrap();
    let remote=layer_scope_key(None,Some("same-name-a"),"minecraft:overworld").unwrap();
    assert_ne!(a,b);assert_ne!(a,nether);assert_ne!(a,remote);
    assert_ne!(layer_scope_file(&a),layer_scope_file(&b));
    assert_ne!(layer_scope_file(&a),layer_scope_file(&nether));
    assert!(layer_scope_key(None,None,"minecraft:overworld").is_none());
    assert!(layer_scope_key(Some(" "),None,"minecraft:overworld").is_none());
    for axis in 0..3 { for mode in [LayerMode::All,LayerMode::Single,LayerMode::Above,LayerMode::Below,LayerMode::Range]{
        let p=LayerPrefs{axis,mode,first:4,last:9};let bytes=p.encode(&a);
        assert_eq!(LayerPrefs::decode(&bytes,&a),Some(p));
        assert_eq!(LayerPrefs::decode(&bytes,&b),None);
        assert_eq!(LayerPrefs::decode(&bytes,&nether),None);
        assert_eq!(LayerPrefs::decode(&bytes[..11],&a),None);
        let mut bad=bytes.clone();bad[4]=9;assert_eq!(LayerPrefs::decode(&bad,&a),None);
        let mut bad=bytes.clone();bad[5]=9;assert_eq!(LayerPrefs::decode(&bad,&a),None);
        let mut ui=Ui::default();ui.auto_place=true;p.apply(&mut ui,[3,6,10]);
        assert_eq!(ui.layer_axis,axis);assert_eq!(ui.layer_mode,mode);
        assert_eq!(ui.layer,4.min([2,5,9][axis]));assert_eq!(ui.layer_end,9.min([2,5,9][axis]));
        assert!(!ui.auto_place);
    }}
    let bad=LayerPrefs{axis:1,mode:LayerMode::Range,first:9,last:4}.encode(&a);
    assert_eq!(LayerPrefs::decode(&bad,&a),None);
    assert_eq!(LayerPrefs::initial(2,None),LayerPrefs{axis:1,mode:LayerMode::All,first:2,last:2});
    assert_eq!(LayerPrefs::initial(2,Some(7)),LayerPrefs{axis:1,mode:LayerMode::Single,first:7,last:7});
}

#[test]
fn clipping_never_overwrites_requested_range_and_real_edits_persist(){
    let mut ui=Ui::default();
    let original=LayerPrefs{axis:0,mode:LayerMode::Range,first:4,last:9};
    let mut state=LayerState{current:Some(original),written:Some(original),..LayerState::default()};
    for size in [[12,5,3],[3,5,12],[12,5,3]] {
        ui.auto_place=true;
        state.select_for_model(0,None).apply(&mut ui,size);
        assert_eq!((ui.layer,ui.layer_end),if size[0]==3{(2,2)}else{(4,9)});
        assert_eq!(state.current,Some(original));assert_eq!(state.pending_write(),None);assert!(!ui.auto_place);
    }
    // Same clipped boundary press is a no-op. A real edit while narrow
    // changes only the edited endpoint, not the unseen requested upper bound.
    state.select_for_model(0,None).apply(&mut ui,[3,5,12]);
    let clipped=LayerPrefs::capture(&ui);state.edit(clipped,clipped);assert_eq!(state.pending_write(),None);
    ui.layer=1;state.edit(clipped,LayerPrefs::capture(&ui));
    let changed=LayerPrefs{first:1,..original};assert_eq!(state.pending_write(),Some(changed));
    let key=layer_scope_key(Some("regression"),None,"minecraft:overworld").unwrap();
    let reloaded=LayerPrefs::decode(&changed.encode(&key),&key).unwrap();
    reloaded.apply(&mut ui,[12,5,3]);assert_eq!((ui.layer,ui.layer_end),(1,9));assert!(!ui.auto_place);
    let mut fresh=LayerState::default();fresh.select_for_model(0,None);assert_eq!(fresh.pending_write(),None);
    // Switching axes deliberately resets both endpoints, even from a clipped zero.
    let before=LayerPrefs::capture(&ui);ui.layer_axis=2;ui.layer=0;ui.layer_end=0;
    state.edit(before,LayerPrefs::capture(&ui));assert_eq!(state.pending_write(),Some(LayerPrefs{axis:2,mode:LayerMode::Range,first:0,last:0}));
}

#[cfg(test)]
#[test]
fn manual_placement_restriction_respects_real_subregions_and_layer(){
 let boxes=vec![([0,0,0],[5,3,5]),([30,0,0],[32,3,5])];
 assert!(near_regions(&boxes,[-2,1,0]));
 assert!(!near_regions(&boxes,[-3,1,0]));
 assert!(!near_regions(&boxes,[17,1,0]));
 assert!(near_regions(&boxes,[28,1,0]));
 assert_eq!(local_cell([-22,80,5],[-25,78,6]),Some([3,2,-1]));
 assert_eq!(restricted_cell(false,false,false,None,1),None);
 assert_eq!(restricted_cell(true,true,false,Some(1),1),Some(RestrictionReason::Occupied));
 assert_eq!(restricted_cell(true,false,true,Some(1),1),Some(RestrictionReason::OutsideLayer));
 assert_eq!(restricted_cell(true,true,true,None,1),Some(RestrictionReason::Air));
 assert_eq!(restricted_cell(true,true,true,Some(2),1),Some(RestrictionReason::WrongMaterial));
 assert_eq!(restricted_cell(true,true,true,Some(1),1),None);
 assert!(slab_merges("minecraft:stone_slab[type=bottom,waterlogged=false]",true,[0,1,0],0.5));
 assert!(!slab_merges("minecraft:stone_slab[type=bottom,waterlogged=false]",true,[0,-1,0],0.0));
 assert!(!slab_merges("minecraft:stone_slab[type=double,waterlogged=false]",true,[0,1,0],1.0));
}

#[test]fn rail_models_all_shapes_join_at_exact_block_edges(){
    let pos=|m:[f32;12],x:f32,z:f32|[m[0]*x+m[2]*z+m[3],m[4]*x+m[5]/16.+m[6]*z+m[7],m[8]*x+m[10]*z+m[11]];
    for base in ["rail","powered_rail","detector_rail","activator_rail"]{for powered in if base=="rail"{vec![false]}else{vec![false,true]}{
        for shape in ["north_south","east_west","ascending_north","ascending_east","ascending_south","ascending_west","south_east","south_west","north_east","north_west"]{
            if base!="rail"&&matches!(shape,"south_east"|"south_west"|"north_east"|"north_west"){continue}
            let state=format!("minecraft:{base}[waterlogged=false,shape={shape},powered={powered}]");
            let i=ghost_model_index(&state).unwrap();let key=crate::ghost_models::GHOST_MODEL_KEYS[i as usize];assert_eq!(rail_model_key(&state).unwrap(),key);
            let m=rail_matrix(key).unwrap();let vertices=[pos(m,0.,0.),pos(m,0.,1.),pos(m,1.,0.),pos(m,1.,1.)];
            let lo=1./16.+0.015;let rise=shape.starts_with("ascending_");
            for [x,y,z] in vertices{assert!((0.0..=1.0).contains(&x)&&(0.0..=1.0).contains(&z));let expected=match shape{"ascending_north"=>lo+1.-z,"ascending_south"=>lo+z,"ascending_east"=>lo+x,"ascending_west"=>lo+1.-x,_=>lo};assert!((y-expected).abs()<1e-5,"{shape} {y} {expected}");assert!(y<=lo+if rise{1.01}else{0.01});}
        }
    }}
}

#[test]fn lever_and_wire_state_models_follow_vanilla_geometry_and_tint(){
 for face in ["floor","wall","ceiling"]{for facing in ["north","east","south","west"]{for power in [false,true]{
  let s=format!("minecraft:lever[face={face},facing={facing},powered={power}]");let i=ghost_model_index(&s).unwrap();let key=crate::ghost_models::GHOST_MODEL_KEYS[i as usize];assert_eq!(redstone_model_key(&s).unwrap(),key);let m=lever_matrix(key).unwrap();
  let p=[m[0]*0.5+m[2]*0.5+m[3],m[4]*0.5+m[6]*0.5+m[7],m[8]*0.5+m[10]*0.5+m[11]];
  match (face,facing){("floor",_)=>assert!(p[1]<0.01),("ceiling",_)=>assert!(p[1]>0.99),("wall","north")=>assert!(p[2]>0.99),("wall","south")=>assert!(p[2]<0.01),("wall","east")=>assert!(p[0]<0.01),("wall","west")=>assert!(p[0]>0.99),_=>panic!()}
 }}}
 let dirs=["none","side","up"];
 for a in dirs{for b in dirs{for c in dirs{for d in dirs{
 let s=format!("minecraft:redstone_wire[north={a},east={b},south={c},west={d},power=12]");let index=ghost_model_index(&s).unwrap();assert_eq!(crate::ghost_models::GHOST_MODEL_KEYS[index as usize],redstone_model_key(&s).unwrap());assert_eq!(wire_power(&s),12);
 }}}}
 assert_eq!(wire_tint(0,0xa6ffffff),0xa64c0000);assert_eq!(wire_tint(15,0xa6ffffff),0xa6ff3200);assert_eq!(wire_tint(255,0xa6e8e8e8),0xa6e8e8e8);
}

#[test]fn mobile_position_controls_fit_and_use_real_actions(){
 for (w,h) in [(240.,180.),(320.,240.),(480.,270.),(1024.,768.)]{
        let (panel,rects)=position_editor_layout(w,h,12);
        let (compact,compact_rects)=position_editor_layout(w,h,4);
        assert!(compact_rects.len()==4&&compact[1]+compact[3]<=h&&compact[3]<panel[3]);
    assert!(panel[0]+panel[2] < w*0.5+5.&&panel[1]+panel[3]<=h);
    let targets=position_targets(4,1,false);
    assert!(targets[0].0==Target::Button(Btn::Aim)&&targets[1].0==Target::Button(Btn::AimCorner)&&targets[11].0==Target::PositionDone);
    for (i,a) in rects.iter().enumerate(){
       assert!(a[0]>=panel[0]&&a[0]+a[2]<=panel[0]+panel[2]+0.01&&a[1]>=panel[1]&&a[1]+a[3]<=panel[1]+panel[3]+0.01&&a[2]>0.&&a[3]>0.);
       for b in rects.iter().skip(i+1){assert!(a[0]+a[2]<=b[0]+0.01||b[0]+b[2]<=a[0]+0.01||a[1]+a[3]<=b[1]+0.01||b[1]+b[3]<=a[1]+0.01);}
    }
 }
}
#[test]fn position_center_corner_and_checked_nudges(){
 assert_eq!(hit_origin([10,64,-10],[9,10,6],3,true),Some([6,62,-13]));
 assert_eq!(hit_origin([10,64,-10],[9,10,6],3,false),Some([10,62,-10]));
 assert_eq!(hit_origin([i32::MIN,0,0],[9,10,6],3,true),None);
 assert_eq!(moved_origin([10,62,-10],[-1,1,0],4),Some([6,66,-10]));
 assert_eq!(moved_origin([i32::MAX,0,0],[1,0,0],16),None);
 assert!(valid_projection_origin([-30_000_000,-64,29_999_990],[1,16,10]));
 assert!(!valid_projection_origin([29_999_999,0,0],[2,1,1]));
}
