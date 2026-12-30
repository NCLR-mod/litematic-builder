//! 投影搭建器（客户端浮层版）：读 `.litematic`，在创造模式世界里按层从下往上铺出来。
//! 入口：进世界后左上角「投影」按钮打开客户端面板；不再用木棍或原版箱子菜单。

mod bridge;
mod client;
mod ghost_exact;
mod ghost_models;
mod hud;
mod litematic;
mod litematic_write;
mod nbt;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use horizon_core::nbt::JavaString;
use mod_api::prelude::*;
use mod_api::{
    BlockEdit, BlockRun, BlockState, ClipBlock, ClipFluid, Capability, ClientHost, HostBlockStates, SoundSource, ConfigPath, Flow, GuiLayerDrawEvent, GuiRenderPostEvent,
    backend_mut_of, backend_of, BlockSide, Host, HostTransaction, Hooks, Identifier,
    GameMode, Hand, ItemKey, ItemResource,
    ItemStack, LevelRef, MenuClickedEvent, MenuClosedEvent, MenuReplace, MouseScrollingEvent,
    Command, CommandArgumentValue, CommandSource, PlayerLoggedOutEvent, PlayerRef, Registrar,
    RegistrationContext,
    RegisterCommandsEvent, RegisterGuiLayersEvent, ResourceHandler, RunModCommandEvent,
    ScheduledTaskEvent, TaskId, ClientTickPostEvent, ClientLevelLoadEvent, ClientLevelUnloadEvent, SubmitCustomGeometryEvent, PlayerLoggedInEvent,
    ModelBakingCompletedEvent, StandaloneModelsEvent,
    ServerHost, ServerStartedEvent, ServerTickEvent, ServerTickPhase, Tag,
    Text, TouchInputEvent,
    ITEMS,
};

/// 投影文件放在 <游戏目录>/horizon-mod-data/litematic_builder/schematics/
const DATA_DIR: &str = "schematics";
/// 每 tick 最多铺多少格
/// 0.7.3：每 tick 最多处理多少格。原来 4000 格每格还要跨 wasm 边界读一次
/// 区块状态，大投影会撑爆宿主单次 100 ms 的调用预算（钩子被直接掐断）；
/// 降到 1200 后 8 万多格也能稳定分几十个 tick 铺完。
const BLOCKS_PER_TICK: usize = 2000;
/// 一次 server_tick 里增量解析最多用掉的工作量（单位≈原生 1ns，见 litematic.rs）。
/// 客户端给每次 hook 调用的预算只有 100 ms，超时这次调用会被整个丢弃，
/// 所以大投影必须在很多个 tick 里一点点解析，不能一口气啃完。
const PARSE_BUDGET: i64 = 400_000;
/// 一次 tick 里整理多少条投影段（建 Plan：映射方块、统计材料）
const PLAN_BUDGET: usize = 40_000;
/// 解析中每隔多少 tick 报一次进度（20 tick = 1 秒）
const PROGRESS_TICKS: u64 = 40;
/// 连续多少个 tick 毫无进展就判定卡死并放弃（每 tick 至少两次推进机会）
const STALL_LIMIT: u64 = 240;
/// 解析任务用的定时回调 token
const PARSE_TOKEN: u64 = 0x6c69_7465_6d61_7431;
/// 单个文件读取上限
const MAX_FILE_BYTES: usize = 120 << 20;
/// 读盘最多试几次（被宿主预算掐断时不会自己重来，只能下一 tick 再撞）
const MAX_READ_TRIES: u8 = 3;
/// 超过这个大小就先提醒一句（跨边界拷贝是整份的）
const BIG_FILE_WARN: u64 = 2 << 20;
const ROWS: u8 = 6;
const SLOTS: usize = 54;
const FILE_SLOTS: usize = 45;
/// 首次运行自动建的占位文件，顺手当说明
const README_NAME: &str = "把投影文件放这里.txt";
const README_TEXT: &str = "把 .litematic 投影文件放进这个文件夹（schematics），\n进入世界后点左上角「投影」按钮打开主菜单。\n\n主菜单只保留：\n  加载蓝图 / 卸载蓝图        选择或卸载 .litematic 投影\n  材料清单                    查看加载蓝图所需的各种方块和数量\n  分层搭建                    整栋/单层预览切换，逐层翻看虚影\n  自动放置                    设置落点后按背包/箱子材料自动放置（可选整栋或当前层）\n  保存当前建筑                以玩家或准星为中心框选区域，保存成 .litematic 投影文件\n\n保存的文件会自动命名为 saved_1.litematic、saved_2.litematic…\n放在 horizon-mod-data/litematic_builder/schematics/ 目录里。\n";

// ── 数据 ──────────────────────────────────────────────────────────────

struct Plan {
    source: String,
    palette: Vec<BlockState>,
    /// 每个调色板项对应的物品（石头/木板…），没有物品形态的为 None
    items: Vec<Option<ItemKey>>,
    unit_costs: Vec<u32>,
    /// 每个调色板项的可读名字，用于材料提示
    labels: Vec<String>,
    /// 每个调色板项原始方块串（`minecraft:white_concrete`），给客户端查图标
    raw: Vec<String>,
    /// 整个投影每种物品需要多少
    needed: HashMap<ItemKey, u64>,
    /// 每 y 一层的压缩 X 连续段
    layers: Vec<Vec<litematic::Run>>,
    size: [i32; 3],
    /// 实际有方块的最低层（相对投影底部的 y 偏移，跳过空气边）
    first_layer: usize,
    /// 实际有方块的最高层（含）
    last_layer: usize,
    total: u64,
    skipped: u64,
}

/// 背包里的一格，生存搭建时从这里扣材料
struct Job {
    owner: u128,
    plan: Arc<Plan>,
    dimension: String,
    origin: [i32; 3],
    next_layer: usize,
    /// 当前层铺到第几个压缩段
    layer_cursor: usize,
    /// 当前压缩段里已经铺了几个方块
    run_offset: u32,
    placed: u64,
    /// 本次实际要铺的总格数与有效层范围（高度裁剪后）
    total: u64,
    valid_last_layer: usize,
    /// 本任务动态 force-load 过的区块，结束时统一释放
    forced_chunks: HashSet<[i32; 2]>,
    /// 生存模式：从背包扣材料；创造模式直接生成
    consume: bool,
    /// 材料不足或区块没加载时暂停，等玩家补货后点「继续」
    waiting: bool,
    /// 连续多少个 tick 一格都没写进去
    stall: u32,
    /// 暂停了多少 tick，用来节流刷新右侧清单
    wait_ticks: u32,
    /// 这次暂停是不是因为区块没加载
    chunk_pause: bool,
    /// 整栋蓝图一键搭建：完工后自动卸载投影；单层搭建保留投影
    auto_unload: bool,
    /// 逐格测试模式：每 5 tick 只放 1 格（约 4 格/秒），创造模式也生效
    slow: bool,
    slow_clock: u32,
    /// 本次任务真正需要放的新方块材料（已存在于世界里的同状态方块不算）
    required: HashMap<ItemKey, u64>,
    /// 这个任务还没铺的材料（开工时 = required，铺一格减一格）
    left: HashMap<ItemKey, u64>,
}

#[derive(Default)]
struct Ui {
    page: u8,
    files: Vec<String>,
    offset: usize,
    window: i32,
    /// 打开菜单时玩家脚下的方块坐标，作拿不到实时坐标时的兜底
    anchor: Option<[i32; 3]>,
}

/// 每个玩家自己的东西：载入好的投影、取料箱、落点偏好、材料缓存
#[derive(Default)]
struct PlayerData {
    /// 载入好、还没开工的投影
    pending: Option<Arc<Plan>>,
    /// 绑定的取料箱位置（背包不够时从这里拿）
    chests: Vec<[i32; 3]>,
    /// true = 以玩家为中心铺（容易把人埋进墙里）；false = 铺在身前的空地（默认）
    centered: bool,
    /// 未开工时按当前落点缓存的材料需求（投影名、维度、落点、需求）
    need_cache: Option<(String, String, [i32; 3], HashMap<ItemKey, u64>)>,
    /// 这个玩家上一条提示（显示在控制页）
    status: String,
    /// 菜单点了「自动放置」后，等投影解析完就自动开工：落点 + 只放哪一层（None=整栋）+ 是否逐格
    auto_req: Option<([i32; 3], Option<usize>, bool)>,
    /// 本次开工前先扫描玩家周围多少格内的箱子（0=不扫描）
    auto_chest_radius: i32,
    /// 材料替换表：蓝图原始方块名 -> 替换成的方块名
    overrides: HashMap<String, String>,
    /// 忽略不放置的蓝图方块名
    ignored: HashSet<String>,
    /// 材料清单请求：等投影解析完后把清单推给客户端
    mat_req: bool,
    /// 投影旋转（0..3）与镜像
    rot: u8,
    mirror: bool,
}

/// 允许使用的最低权限等级：2 = 服务器管理员（单机房主是 4，不受影响）
const DEFAULT_LEVEL: u8 = 2;

/// 正在扫描「保存当前建筑」的区域：跨 tick 逐格读方块，最后写 .litematic
struct SaveJob {
    owner: u128,
    name: String,
    dimension: String,
    min: [i32; 3],
    size: [i32; 3],
    cursor: usize,
    grid: Vec<u16>,
    palette: Vec<String>,
    state_cache: HashMap<BlockState, u16>,
    total_volume: usize,
}

#[derive(Clone)]
struct SavedActive {
    owner: u128,
    source: String,
    origin: [i32; 3],
    layer: i32,
    building: bool,
    next_layer: usize,
    layer_cursor: usize,
    run_offset: u32,
    placed: u64,
    total: u64,
    valid_last_layer: usize,
    dimension: String,
}

struct State {
    /// 按玩家分开的投影/取料箱/落点，服务器上多人互不干扰
    players: HashMap<u128, PlayerData>,
    /// 正在解析/整理的投影文件；解析跨 tick 进行，避免撑爆 hook 预算
    loading: Option<Loading>,
    /// 已点选、等下一 tick 才读盘的文件（读大文件本身就可能吃掉整次调用的预算，
    /// 所以点击时一件事都不做）
    want: Option<(u128, String)>,
    /// 读盘重试次数：真读不动就放弃并告诉玩家，不要每 tick 无限撞
    want_tries: u8,
    /// 解析用的定时回调句柄（server_tick 之外的第二条推进通道）
    parse_task: Option<TaskId>,
    /// 全局同一时间只跑一个搭建任务
    job: Option<Job>,
    ui: HashMap<u128, Ui>,
    dirs_ok: bool,
    /// 没开工时要看材料清单的人
    panel_owners: HashSet<u128>,
    /// tick 计数，用来节流刷新
    ticks: u64,
    /// 每个玩家上一次执行手持自动放置的服务端 tick（限制每 4 tick 最多 1 格，防止积压请求一次性爆发）
    auto_last: HashMap<u128, u64>,
    /// 允许使用的最低权限等级（0~4），默认 2
    min_level: u8,
    /// 正在扫描保存的建筑区域
    save: Option<SaveJob>,
    /// 玩家重进存档时从世界数据文件读出的待恢复投影/任务
    restore: Option<SavedActive>,
    /// 最近一次推给玩家的进度面板（完成后用它显示 100%）
    last_panel: HashMap<u128, hud::PanelState>,
    /// 完成面板自动收起的 tick
    panel_hide_at: HashMap<u128, u64>,
    /// 位置调整「灵魂出窍」：记录进入前的游戏模式/身体位置与朝向，确认或掉线时恢复
    spirit: HashMap<u128, (GameMode, [f64; 3], [f32; 2])>,
}

impl Default for State {
    fn default() -> Self {
        State {
            players: HashMap::new(),
            loading: None,
            want: None,
            want_tries: 0,
            parse_task: None,
            job: None,
            ui: HashMap::new(),
            dirs_ok: false,
            panel_owners: HashSet::new(),
            ticks: 0,
            auto_last: HashMap::new(),
            min_level: DEFAULT_LEVEL,
            save: None,
            restore: None,
            last_panel: HashMap::new(),
            panel_hide_at: HashMap::new(),
            spirit: HashMap::new(),
        }
    }
}

impl State {
    fn data(&self, uuid: u128) -> Option<&PlayerData> {
        self.players.get(&uuid)
    }

    fn data_mut(&mut self, uuid: u128) -> &mut PlayerData {
        self.players.entry(uuid).or_default()
    }

    fn pending_of(&self, uuid: u128) -> Option<Arc<Plan>> {
        self.players.get(&uuid).and_then(|data| data.pending.clone())
    }

    fn chests_of(&self, uuid: u128) -> Vec<[i32; 3]> {
        self.players
            .get(&uuid)
            .map(|data| data.chests.clone())
            .unwrap_or_default()
    }

    fn centered_of(&self, uuid: u128) -> bool {
        self.players.get(&uuid).is_some_and(|data| data.centered)
    }
}

#[derive(Default)]
struct LitematicBuilder {
    state: Mutex<State>,
}

// ── 图标 ──────────────────────────────────────────────────────────────

fn json_component_text(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!(r#"{{"text":"{escaped}"}}"#)
}

fn icon(host: &mut dyn ServerHost, item: &str, name: String, count: u8) -> Option<ItemStack> {
    let identifier = Identifier::parse(&format!("minecraft:{item}")).ok()?;
    let key = host.item_key(&identifier)?;
    let mut stack = ItemStack::new(key, count.clamp(1, 64) as u32)?;
    let mut components = BTreeMap::new();
    components.insert(
        JavaString::from("minecraft:custom_name"),
        Tag::String(JavaString::from(json_component_text(&name).as_str())),
    );
    let _ = stack.set_components(components);
    Some(stack)
}


fn tell(host: &mut dyn ServerHost, _state: &Mutex<State>, message: &str) {
    tell_fallback(host, message);
}

/// 只告诉某个玩家（服务器上不能广播给所有人）
fn tell_to(host: &mut dyn ServerHost, state: &Mutex<State>, uuid: u128, message: &str) {
    if let Ok(mut guard) = state.lock() {
        guard.data_mut(uuid).status = message.to_string();
    }
    match host.player(uuid) {
        Some(player) => {
            let _ = player.tell(host, Text::literal(message));
        }
        None => tell_fallback(host, message),
    }
}

/// 这次点击/这条指令他能不能用：只有自己一个人在玩（单机）时永远放行，
/// 服务器上多人时按 min_level 卡权限（默认 2 级 = 管理员）
fn gate(host: &mut dyn ServerHost, state: &Mutex<State>, uuid: u128) -> Result<(), String> {
    let min = state.lock().map(|guard| guard.min_level).unwrap_or(DEFAULT_LEVEL);
    if min == 0 {
        return Ok(());
    }
    let level = host
        .player(uuid)
        .and_then(|player| player.permission_level(host))
        .unwrap_or(0);
    if level >= min {
        return Ok(());
    }
    if host.players().server_players().len() <= 1 {
        return Ok(());
    }
    Err(format!(
        "投影搭建需要 {min} 级权限（你当前 {level} 级）；管理员可用 /litematic perm <0-4> 调整门槛"
    ))
}

/// 拿不到玩家对象时退化成广播。
fn tell_fallback(host: &mut dyn ServerHost, message: &str) {
    let text = message
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    let _ = host
        .commands()
        .run_command(&format!("tellraw @a {{\"text\":\"{text}\"}}"));
}

/// 首次运行时把 schematics 目录建出来（写文件会一并建父目录）。
fn ensure_data_dir(host: &mut dyn ServerHost) -> bool {
    let Ok(path) = ConfigPath::new(&format!("{DATA_DIR}/{README_NAME}")) else {
        return false;
    };
    let files = host.data_files();
    if matches!(files.stat(&path), Ok(Some(_))) {
        return true;
    }
    files.write(&path, README_TEXT.as_bytes()).is_ok()
}

const ACTIVE_FILE: &str = "active.txt";

fn hex_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for b in text.as_bytes() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn hex_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16);
        let lo = (bytes[i + 1] as char).to_digit(16);
        if let (Some(hi), Some(lo)) = (hi, lo) {
            out.push(((hi << 4) | lo) as u8);
        }
        i += 2;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn write_active(host: &mut dyn ServerHost, saved: &SavedActive) {
    let text = format!(
        "owner={}\nsource={}\norigin={},{},{}\nlayer={}\nbuilding={}\nnext={}\ncursor={}\noffset={}\nplaced={}\ntotal={}\nlast={}\ndimension={}\n",
        saved.owner,
        hex_encode(&saved.source),
        saved.origin[0], saved.origin[1], saved.origin[2],
        saved.layer,
        if saved.building { 1 } else { 0 },
        saved.next_layer,
        saved.layer_cursor,
        saved.run_offset,
        saved.placed,
        saved.total,
        saved.valid_last_layer,
        hex_encode(&saved.dimension),
    );
    if let Ok(path) = ConfigPath::new(ACTIVE_FILE) {
        let _ = host.world_data_files().write(&path, text.as_bytes());
    }
}

fn clear_active(host: &mut dyn ServerHost) {
    if let Ok(path) = ConfigPath::new(ACTIVE_FILE) {
        let _ = host.world_data_files().write(&path, b"");
    }
}

fn read_active(host: &mut dyn ServerHost) -> Option<SavedActive> {
    let path = ConfigPath::new(ACTIVE_FILE).ok()?;
    let bytes = host.world_data_files().read(&path).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut owner: Option<u128> = None;
    let mut source = String::new();
    let mut origin = [0i32; 3];
    let mut layer = -1i32;
    let mut building = false;
    let mut next_layer = 0usize;
    let mut layer_cursor = 0usize;
    let mut run_offset = 0u32;
    let mut placed = 0u64;
    let mut total = 0u64;
    let mut valid_last_layer = 0usize;
    let mut dimension = String::new();
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k {
            "owner" => owner = v.parse().ok(),
            "source" => source = hex_decode(v),
            "origin" => {
                let p: Vec<i32> = v.split(',').filter_map(|n| n.parse().ok()).collect();
                if p.len() == 3 { origin = [p[0], p[1], p[2]]; }
            }
            "layer" => layer = v.parse().unwrap_or(-1),
            "building" => building = v == "1",
            "next" => next_layer = v.parse().unwrap_or(0),
            "cursor" => layer_cursor = v.parse().unwrap_or(0),
            "offset" => run_offset = v.parse().unwrap_or(0),
            "placed" => placed = v.parse().unwrap_or(0),
            "total" => total = v.parse().unwrap_or(0),
            "last" => valid_last_layer = v.parse().unwrap_or(0),
            "dimension" => dimension = hex_decode(v),
            _ => {}
        }
    }
    let owner = owner?;
    if source.is_empty() { return None; }
    Some(SavedActive {
        owner, source, origin, layer, building, next_layer, layer_cursor,
        run_offset, placed, total, valid_last_layer, dimension,
    })
}

/// 当前正在搭建时，把任务进度写进存档自带的数据目录
fn persist_job(host: &mut dyn ServerHost, state: &Mutex<State>) {
    let saved = {
        let guard = state.lock().unwrap();
        guard.job.as_ref().map(|job| SavedActive {
            owner: job.owner,
            source: job.plan.source.clone(),
            origin: job.origin,
            layer: -1,
            building: true,
            next_layer: job.next_layer,
            layer_cursor: job.layer_cursor,
            run_offset: job.run_offset,
            placed: job.placed,
            total: job.total,
            valid_last_layer: job.valid_last_layer,
            dimension: job.dimension.clone(),
        })
    };
    if let Some(saved) = saved {
        write_active(host, &saved);
    }
}

fn blank() -> Vec<Option<ItemStack>> {
    vec![None; SLOTS]
}

// ── 文件列表 ──────────────────────────────────────────────────────────

fn scan_litematic(
    files: &'static dyn mod_api::ConfigFiles,
    folder: &ConfigPath,
    prefix: &str,
    depth: u8,
    out: &mut Vec<String>,
) {
    let mut after: Option<String> = None;
    for _ in 0..8 {
        let Ok(page) = files.list(folder, after.as_deref(), 64) else {
            break;
        };
        if page.is_empty() {
            break;
        }
        after = page.last().map(|entry| entry.name.clone());
        for entry in page {
            let rel = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            if entry.stat.kind == mod_api::ConfigEntryKind::Folder {
                if depth > 1
                    && let Ok(sub) = ConfigPath::new(&rel)
                {
                    scan_litematic(files, &sub, &rel, depth - 1, out);
                }
            } else if entry.name.to_ascii_lowercase().ends_with(".litematic") {
                out.push(rel);
            }
        }
    }
}

/// 服务端列表：和客户端一样从 data_files() 根目录递归扫 3 层，返回相对根的路径
/// （例如 `schematics/a.litematic`）。
fn list_files(host: &mut dyn ServerHost) -> Vec<String> {
    let _ = ensure_data_dir(host);
    let mut names: Vec<String> = Vec::new();
    scan_litematic(host.data_files(), &ConfigPath::root(), "", 3, &mut names);
    names.sort();
    names.dedup();
    names
}

fn files_items(host: &mut dyn ServerHost, files: &[String], offset: usize) -> Vec<Option<ItemStack>> {
    let mut items = blank();

    for (slot, name) in files.iter().skip(offset).take(FILE_SLOTS).enumerate() {
        let label = name.trim_end_matches(".litematic");
        items[slot] = icon(host, "paper", format!("{}. {}", offset + slot + 1, label), 1);
    }

    if offset > 0 {
        items[45] = icon(host, "arrow", "← 上一页".to_string(), 1);
    }
    if files.len() > offset + FILE_SLOTS {
        items[46] = icon(host, "arrow", "下一页 →".to_string(), 1);
    }
    items[48] = icon(host, "clock", "刷新文件列表".to_string(), 1);
    items[49] = icon(
        host,
        "writable_book",
        format!(
            "共 {} 个投影\n点格子载入\n文件放在 horizon-mod-data/litematic_builder/{DATA_DIR}",
            files.len()
        ),
        1,
    );
    items[53] = icon(host, "barrier", "关闭".to_string(), 1);
    items
}

struct JobView {
    source: String,
    total: u64,
    next_layer: usize,
    layers: usize,
    placed: u64,
    waiting: bool,
}

fn control_items(
    host: &mut dyn ServerHost,
    plan: Option<&Plan>,
    job: Option<&JobView>,
    status: &str,
    owner: u128,
    dimension: &str,
    chests: &[[i32; 3]],
    centered: bool,
) -> Vec<Option<ItemStack>> {
    let mut items = blank();
    let bound = chests.len();

    items[4] = match plan {
        Some(plan) => icon(
            host,
            "filled_map",
            format!(
                "已载入：{}\n{}×{}×{}\n共 {} 格{}",
                plan.source,
                plan.size[0],
                plan.size[1],
                plan.size[2],
                plan.total,
                if plan.skipped > 0 {
                    format!("\n跳过 {} 格（认不出的方块）", plan.skipped)
                } else {
                    String::new()
                }
            ),
            1,
        ),
        None => icon(
            host,
            "filled_map",
            "还没有载入投影\n先点「文件列表」选一个".to_string(),
            1,
        ),
    };

    if let Some(plan) = plan {
        let label = match job {
            Some(job) if job.waiting => {
                format!("继续搭建\n已铺 {}/{} 格，补好材料或走近后点这里", job.placed, job.total)
            }
            Some(_) => format!("正在搭建 {} 格\n想停下就点「中止」", plan.total),
            None => "开始搭建\n以脚下为中心，从最底层往上铺".to_string(),
        };
        items[20] = icon(host, "emerald_block", label, 1);
    }

    // 材料清单：创造不消耗，生存按背包实有数量算
    if let Some(plan) = plan {
        let creative = host
            .player(owner)
            .and_then(|player| player.is_creative(host))
            .unwrap_or(false);
        let mut text = String::from("材料清单（详细清单在屏幕右侧）\n");
        if creative {
            text.push_str("创造模式：直接生成，不消耗背包");
        } else {
            let have = available_counts(host, owner, dimension, chests, plan);
            let mut list: Vec<(String, i32, i32)> = plan
                .needed
                .iter()
                .map(|(key, need)| {
                    (
                        label_for(plan, *key),
                        *need as i32,
                        have.get(key).copied().unwrap_or(0),
                    )
                })
                .collect();
            list.sort_by(|a, b| b.1.cmp(&a.1));
            let short = list.iter().filter(|(_, need, owned)| owned < need).count();
            if short == 0 {
                text.push_str("✔ 材料齐了，可以一键开工");
            } else {
                text.push_str(&format!("✘ 还缺 {short} 种，材料不齐不会开工"));
            }
            for (label, need, owned) in list.iter().take(6) {
                let mark = if owned >= need { "✔" } else { "✘" };
                text.push_str(&format!("\n{mark} {label} ×{need}（已有 {owned}）"));
            }
            if list.len() > 6 {
                text.push_str(&format!("\n…还有 {} 种", list.len() - 6));
            }
            if bound > 0 {
                let want: HashMap<ItemKey, i32> = plan
                    .needed
                    .iter()
                    .map(|(key, need)| (*key, *need as i32))
                    .collect();
                let chest_only = chest_counts(host, dimension, chests, &want);
                text.push_str(&format!(
                    "\n\n已绑定 {bound} 个取料箱，读到手 {} 种材料",
                    chest_only.len()
                ));
                let mut top: Vec<(String, i32)> = chest_only
                    .iter()
                    .map(|(key, count)| (label_for(plan, *key), *count))
                    .collect();
                top.sort_by(|a, b| b.1.cmp(&a.1));
                for (label, count) in top.iter().take(3) {
                    text.push_str(&format!("\n  {label} ×{count}"));
                }
            }
            text.push_str("\n\n开工后按格先扣背包，不够再从取料箱拿");
        }
        items[13] = icon(host, "chest", text, 1);
    }

    // 落点开关：身前空地 / 以玩家为中心
    items[15] = if centered {
        icon(
            host,
            "compass",
            "落点：以你为中心\n点这里改成「铺在身前」（推荐，不会把人埋进墙里）".to_string(),
            1,
        )
    } else {
        icon(
            host,
            "compass",
            "落点：身前空地（推荐）\n会朝你面向的方向铺，离开你 2 格\n点这里改成「以你为中心」".to_string(),
            1,
        )
    };

    // 取料箱：生存模式下材料可以直接从箱子扣
    items[11] = if bound > 0 {
        icon(
            host,
            "chest",
            format!(
                "取料箱：已绑定 {bound} 个\n再点一次重新扫描\n扫描你周围 5 格内的箱子/木桶/漏斗/潜影盒\n箱子里的材料会算进「已有」，建造时直接从箱子扣，不经过背包"
            ),
            bound.min(64) as u8,
        )
    } else {
        icon(
            host,
            "chest",
            "点这里绑定取料箱\n扫描你周围 5 格内的箱子/木桶/漏斗/潜影盒\n绑好后箱子里的材料算进「已有」，建造时直接从箱子扣".to_string(),
            1,
        )
    };
    if bound > 0 {
        items[12] = icon(host, "barrel", format!("清空取料箱绑定\n当前 {bound} 个"), 1);
    }

    items[22] = icon(
        host,
        "redstone_block",
        "取消任务\n清空当前搭建进度（已放的方块保留，材料不退）\n取消后可以重新一键开始".to_string(),
        1,
    );

    items[24] = match job {
        Some(job) => icon(
            host,
            "clock",
            format!(
                "{} {}\n第 {}/{} 层\n{} / {} 格",
                if job.waiting { "已暂停" } else { "正在搭" },
                job.source,
                job.next_layer,
                job.layers,
                job.placed,
                job.total
            ),
            1,
        ),
        None => icon(
            host,
            "clock",
            format!(
                "空闲\n没有正在进行的搭建{}",
                if status.is_empty() {
                    String::new()
                } else {
                    format!("\n\n{status}")
                }
            ),
            1,
        ),
    };

    items[31] = icon(host, "book", "← 文件列表".to_string(), 1);
    items[49] = icon(
        host,
        "writable_book",
        "手持木棍右键可重新打开本菜单".to_string(),
        1,
    );
    items[53] = icon(host, "barrier", "关闭".to_string(), 1);
    items
}

// ── 页面 ──────────────────────────────────────────────────────────────

fn open_page(host: &mut dyn ServerHost, state: &Mutex<State>, uuid: u128, page: u8) {
    {
        let mut guard = state.lock().unwrap();
        let entry = guard.ui.entry(uuid).or_default();
        if page == 0 || entry.files.is_empty() {
            entry.files = list_files(host);
            entry.offset = 0;
        }
        entry.page = page;
    }

    let (files, offset) = {
        let guard = state.lock().unwrap();
        match guard.ui.get(&uuid) {
            Some(ui) => (ui.files.clone(), ui.offset),
            None => return,
        }
    };
    let (pending, job, status) = {
        let guard = state.lock().unwrap();
        let status = guard
            .data(uuid)
            .map(|data| data.status.clone())
            .unwrap_or_default();
        let pending = guard.pending_of(uuid);
        let job = guard.job.as_ref().filter(|job| job.owner == uuid).map(|job| JobView {
            source: job.plan.source.clone(),
            total: job.total,
            next_layer: job.next_layer,
            layers: job.plan.layers.len(),
            placed: job.placed,
            waiting: job.waiting,
        });
        (pending, job, status)
    };

    let items = if page == 0 {
        files_items(host, &files, offset)
    } else {
        let (chests, centered) = {
            let guard = state.lock().unwrap();
            (guard.chests_of(uuid), guard.centered_of(uuid))
        };
        let dimension = view_dimension(host, state, uuid);
        control_items(
            host,
            pending.as_deref(),
            job.as_ref(),
            &status,
            uuid,
            &dimension,
            &chests,
            centered,
        )
    };

    let title = if page == 0 {
        "投影搭建器 · 文件"
    } else {
        "投影搭建器 · 控制"
    };
    let window = host
        .open_menu(uuid, ROWS, Text::literal(title), items, MenuReplace::InPlace)
        .ok()
        .flatten()
        .unwrap_or(-1);

    let mut guard = state.lock().unwrap();
    if let Some(ui) = guard.ui.get_mut(&uuid) {
        ui.window = window;
    }
}

fn refresh_page(host: &mut dyn ServerHost, state: &Mutex<State>, uuid: u128) {
    let (page, window, files, offset) = {
        let guard = state.lock().unwrap();
        match guard.ui.get(&uuid) {
            Some(ui) => (ui.page, ui.window, ui.files.clone(), ui.offset),
            None => return,
        }
    };
    if window < 0 {
        open_page(host, state, uuid, page);
        return;
    }

    let (pending, job, status) = {
        let guard = state.lock().unwrap();
        let status = guard
            .data(uuid)
            .map(|data| data.status.clone())
            .unwrap_or_default();
        let pending = guard.pending_of(uuid);
        let job = guard.job.as_ref().filter(|job| job.owner == uuid).map(|job| JobView {
            source: job.plan.source.clone(),
            total: job.total,
            next_layer: job.next_layer,
            layers: job.plan.layers.len(),
            placed: job.placed,
            waiting: job.waiting,
        });
        (pending, job, status)
    };

    let items = if page == 0 {
        files_items(host, &files, offset)
    } else {
        let (chests, centered) = {
            let guard = state.lock().unwrap();
            (guard.chests_of(uuid), guard.centered_of(uuid))
        };
        let dimension = view_dimension(host, state, uuid);
        control_items(
            host,
            pending.as_deref(),
            job.as_ref(),
            &status,
            uuid,
            &dimension,
            &chests,
            centered,
        )
    };

    if host.menu_set_items(uuid, window, items).is_err() {
        open_page(host, state, uuid, page);
    }
}

// ── 载入与搭建 ────────────────────────────────────────────────────────

/// 投影里的空气类方块（空位），既不铺也不计入材料
pub(crate) fn is_air_state(text: &str) -> bool {
    let id = text.split('[').next().unwrap_or(text).trim();
    if id.is_empty() {
        return true;
    }
    let id = id.strip_prefix("minecraft:").unwrap_or(id);
    matches!(id, "air" | "cave_air" | "void_air" | "structure_void")
}

/// 水/岩浆（含流动形态）。
pub(crate) fn is_fluid_state(text: &str) -> bool {
    let id = text.split('[').next().unwrap_or(text).trim();
    let id = id.strip_prefix("minecraft:").unwrap_or(id);
    matches!(id, "water" | "lava" | "flowing_water" | "flowing_lava")
}

/// 流动形态的流体（level 不为 0）。投影里只保留水源/岩浆源的位置做标记。
pub(crate) fn is_flowing_fluid_state(text: &str) -> bool {
    if !is_fluid_state(text) {
        return false;
    }
    let Some(inner) = text.split('[').nth(1) else { return false; };
    let inner = inner.trim_end_matches(']');
    for pair in inner.split(',') {
        if let Some((k, v)) = pair.split_once('=')
            && k.trim() == "level"
        {
            return v.trim() != "0";
        }
    }
    false
}

/// 某方块要玩家消耗的物品。
///
/// 引擎的 `block_item` 沿用原版 `Block.asItem` 语义：没有对应物品形态的方块
/// （水、岩浆、火、墙上的火把、红石线、耕地、花盆里的植物等）会回退成
/// `minecraft:air`。这个“空气物品”不能当成材料，否则材料清单里就会出现
/// 一种叫「空气」的缺料，生存模式永远凑不齐、没法开工。
fn block_item_key(host: &dyn Host, state: BlockState, air_item: Option<ItemKey>) -> Option<ItemKey> {
    let key = host.block_item(state.block())?;
    if Some(key) == air_item { None } else { Some(key) }
}

/// 逐步把 `Structure` 变成 `Plan`：调色板映射一次做完，逐层的段整理按预算分片，
/// 这样 5 百万段的大投影可以从容摊到很多个 tick 上。
struct PlanBuild {
    source: String,
    palette: Vec<BlockState>,
    items: Vec<Option<ItemKey>>,
    unit_costs: Vec<u32>,
    labels: Vec<String>,
    raw: Vec<String>,
    remap: Vec<u16>,
    layers: Vec<Vec<litematic::Run>>,
    size: [i32; 3],
    needed: HashMap<ItemKey, u64>,
    y: usize,
    total: u64,
    skipped: u64,
    first_layer: usize,
    last_layer: usize,
}

impl PlanBuild {
    fn new(host: &mut dyn ServerHost, name: &str, structure: litematic::Structure, rot: u8, mirror: bool) -> Self {
        let structure = litematic::transform(structure, rot, mirror);
        let mut palette: Vec<BlockState> = Vec::new();
        let mut items: Vec<Option<ItemKey>> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        let mut raw: Vec<String> = Vec::new();
        let mut unit_costs=Vec::new();
        let mut remap: Vec<u16> = vec![litematic::EMPTY; structure.palette.len()];
        let air_item = Identifier::parse("minecraft:air")
            .ok()
            .and_then(|id| host.item_key(&id));
        let bucket_item = |name: &str| -> Option<ItemKey> {
            Identifier::parse(name)
                .ok()
                .and_then(|id| host.item_key(&id))
        };
        let water_bucket = bucket_item("minecraft:water_bucket");
        let lava_bucket = bucket_item("minecraft:lava_bucket");
        for (i, text) in structure.palette.iter().enumerate() {
            // 空气和流动形态的流体跳过；水源/岩浆源保留，用 setblock 正确放置并正常流动
            if is_air_state(text) || is_flowing_fluid_state(text) {
                continue;
            }
            let fluid = is_fluid_state(text);
            if let Some(state) = host.block_state_id(text) {
                remap[i] = palette.len() as u16;
                palette.push(state);
                unit_costs.push(if client::is_double_slab(text){2}else{1});
                let base = text.split('[').next().unwrap_or(text).trim();
                let base_id = base.strip_prefix("minecraft:").unwrap_or(base);
                if fluid {
                    items.push(if base_id.starts_with("lava") {
                        lava_bucket
                    } else {
                        water_bucket
                    });
                    labels.push(if base_id.starts_with("lava") {
                        "岩浆".to_string()
                    } else {
                        "水".to_string()
                    });
                    raw.push(base.to_string());
                } else {
                    items.push(block_item_key(host, state, air_item));
                    labels.push(base_id.to_string());
                    raw.push(base.to_string());
                }
            }
        }
        let sy = structure.size[1].max(0) as usize;
        PlanBuild {
            source: name.to_string(),
            palette,
            items,
            unit_costs,
            labels,
            raw,
            remap,
            layers: structure.layers,
            size: structure.size,
            needed: HashMap::new(),
            y: 0,
            total: 0,
            skipped: 0,
            first_layer: sy,
            last_layer: 0,
        }
    }

    /// 推进最多 `budget` 条段；返回 true 表示整理完了。
    fn step(&mut self, budget: usize) -> bool {
        let mut left = budget.max(1);
        while self.y < self.layers.len() {
            let y = self.y;
            self.y += 1;
            let layer = &mut self.layers[y];
            if layer.is_empty() {
                continue;
            }
            left = left.saturating_sub(layer.len());
            let mut total = 0u64;
            let mut skipped = 0u64;
            let mut added: HashMap<ItemKey, u64> = HashMap::new();
            let remap = &self.remap;
            let items = &self.items;
            let units=&self.unit_costs;
            layer.retain_mut(|run| {
                let mapped = remap
                    .get(run.block as usize)
                    .copied()
                    .unwrap_or(litematic::EMPTY);
                if mapped == litematic::EMPTY {
                    // 没认出来的方块不铺，按方块数计入跳过
                    skipped += u64::from(run.len);
                    return false;
                }
                run.block = mapped;
                let count = u64::from(run.len);
                total += count;
                if let Some(Some(item)) = items.get(mapped as usize).copied() {
                    *added.entry(item).or_insert(0) += count*u64::from(units[mapped as usize]);
                }
                true
            });
            self.total += total;
            self.skipped += skipped;
            for (item, count) in added {
                *self.needed.entry(item).or_insert(0) += count;
            }
            if !layer.is_empty() {
                self.first_layer = self.first_layer.min(y);
                self.last_layer = self.last_layer.max(y);
            }
            if left == 0 {
                break;
            }
        }
        self.y >= self.layers.len()
    }

    fn progress(&self) -> String {
        format!("整理方块 {}/{} 层", self.y, self.layers.len())
    }

    fn finish(mut self) -> Plan {
        let sy = self.size[1].max(0) as usize;
        if self.total == 0 || self.first_layer > sy {
            self.first_layer = 0;
            self.last_layer = 0;
        }
        Plan {
            source: self.source,
            palette: self.palette,
            items: self.items,
            unit_costs:self.unit_costs,
            labels: self.labels,
            raw: self.raw,
            needed: self.needed,
            layers: self.layers,
            size: self.size,
            first_layer: self.first_layer,
            last_layer: self.last_layer,
            total: self.total,
            skipped: self.skipped,
        }
    }
}

/// 解析/整理进行到了哪一步
enum LoadingStage {
    Parse(litematic::Parser),
    Plan(Box<PlanBuild>),
    Empty,
}

/// 一个正在后台解析的投影文件
struct Loading {
    owner: u128,
    name: String,
    stage: LoadingStage,
    /// 已经花了多少 tick，用来节流进度提示
    ticks: u64,
    /// 上次看到的进展量，用来判断是不是卡住了
    last_marker: u64,
    stall: u64,
}

impl Loading {
    fn marker(&self) -> u64 {
        match &self.stage {
            LoadingStage::Parse(parser) => parser.work.iter().sum(),
            LoadingStage::Plan(build) => build.y as u64,
            LoadingStage::Empty => 0,
        }
    }
}

/// 读文件并开始解析；解析本身在 [server_tick] 里分片推进。
fn load(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    uuid: u128,
    name: &str,
) -> Result<String, String> {
    let clean = name.trim().trim_matches('"').replace('\\', "/");
    let clean = if clean.to_ascii_lowercase().ends_with(".litematic") {
        clean
    } else {
        format!("{clean}.litematic")
    };
    // 客户端列表给的是相对 data_files() 根的路径（如 `schematics/a.litematic`）；
    // 老命令 `/litematic load a` 给的可能是裸文件名，校验时两种都接受。
    let ok = ConfigPath::new(&clean).is_ok()
        || ConfigPath::new(&format!("{DATA_DIR}/{clean}")).is_ok();
    if !ok {
        return Err("文件名不合法".to_string());
    }
    {
        let mut guard = state.lock().unwrap();
        if let Some(loading) = guard.loading.as_ref() {
            return Err(format!("{} 还在解析中，等它出来再选别的", loading.name));
        }
        if guard.want.is_some() {
            return Err("上一份投影正在读取，稍等".to_string());
        }
        guard.want = Some((uuid, clean.clone()));
        guard.want_tries = 0;
    }
    Ok(format!("正在读入 {clean}…"))
}

/// tick 里执行：只做读盘 + 建解析器这一件事。
/// 大文件（几百 KB 以上）光是跨边界拷贝就可能接近宿主的单次 100 ms 预算，
/// 所以它必须独占一次调用。
fn read_wanted(host: &mut dyn ServerHost, state: &Mutex<State>) -> bool {
    // 先记账再读：读盘被宿主的单次预算掐断时这一行已经落库，
    // 不会变成每 tick 都撞一次的那种死循环
    let (owner, name, tries) = {
        let mut guard = state.lock().unwrap();
        let Some((owner, name)) = guard.want.clone() else {
            return false;
        };
        guard.want_tries = guard.want_tries.saturating_add(1);
        (owner, name, guard.want_tries)
    };
    // 名字两种形式都可能：相对数据根的 `schematics/a.litematic`（客户端递归列表给的），
    // 或者裸文件名 `a.litematic`（先找 schematics/ 下的同名文件）。
    let mut candidates: Vec<String> = vec![name.clone()];
    let prefixed = format!("{DATA_DIR}/{name}");
    if !name.starts_with(&format!("{DATA_DIR}/")) {
        candidates.push(prefixed);
    }
    let mut paths: Vec<(String, ConfigPath)> = Vec::new();
    for candidate in &candidates {
        if let Ok(path) = ConfigPath::new(candidate) {
            paths.push((candidate.clone(), path));
        }
    }
    if paths.is_empty() {
        let mut guard = state.lock().unwrap();
        guard.want = None;
        guard.want_tries = 0;
        drop(guard);
        tell_to(host, state, owner, "文件名不合法");
        return true;
    }
    if tries > MAX_READ_TRIES {
        let mut guard = state.lock().unwrap();
        guard.want = None;
        guard.want_tries = 0;
        drop(guard);
        tell_to(
            host,
            state,
            owner,
            &format!("{name} 连续 {MAX_READ_TRIES} 次读不进来：文件太大，一次调用读不完"),
        );
        return true;
    }
    // 大文件先看一眼体积：跨边界拷贝是整份来的，超过几 MB 就容易撞上 100 ms 上限
    if tries == 1 {
        for (label, path) in &paths {
            if let Ok(Some(stat)) = host.data_files().stat(path)
                && stat.kind == mod_api::ConfigEntryKind::File
                && stat.len > BIG_FILE_WARN
            {
                tell_to(
                    host,
                    state,
                    owner,
                    &format!(
                        "{label} 有 {} MB，手机上读取可能超时（宿主单次调用约 100 ms），先试一次",
                        stat.len >> 20
                    ),
                );
                break;
            }
        }
    }
    let mut got: Option<Vec<u8>> = None;
    for (_, path) in &paths {
        if let Ok(bytes) = host.data_files().read(path) {
            got = Some(bytes);
            break;
        }
    }
    let bytes = match got {
        Some(bytes) => bytes,
        None => {
            let mut guard = state.lock().unwrap();
            let tries = guard.want_tries;
            if tries >= MAX_READ_TRIES {
                guard.want = None;
                guard.want_tries = 0;
                drop(guard);
                tell_to(
                    host,
                    state,
                    owner,
                    &format!("读不到 {name}：horizon-mod-data/litematic_builder/ 里没有这个文件，检查文件是否还在"),
                );
            }
            return true;
        }
    };
    if bytes.len() > MAX_FILE_BYTES {
        let mut guard = state.lock().unwrap();
        guard.want = None;
        drop(guard);
        tell_to(
            host,
            state,
            owner,
            &format!("文件太大（{} MB），上限 120 MB", bytes.len() >> 20),
        );
        return true;
    }
    let size_kb = bytes.len() >> 10;
    let parser = match litematic::Parser::new(Arc::new(bytes)) {
        Ok(parser) => parser,
        Err(err) => {
            let mut guard = state.lock().unwrap();
            guard.want = None;
            drop(guard);
            tell_to(host, state, owner, &format!("解析失败：{err}"));
            return true;
        }
    };
    {
        let mut guard = state.lock().unwrap();
        guard.want = None;
        guard.want_tries = 0;
        guard.loading = Some(Loading {
            owner,
            name: name.clone(),
            stage: LoadingStage::Parse(parser),
            ticks: 0,
            last_marker: 0,
            stall: 0,
        });
        guard.parse_task = None;
    }
    tell_to(
        host,
        state,
        owner,
        &format!("已读入 {name}（{size_kb} KB），开始解析…"),
    );
    arm_parse_task(host, state);
    true
}

/// 排一个下一 tick 的定时回调用作第二条推进通道（server_tick 之外）。
fn arm_parse_task(host: &mut dyn ServerHost, state: &Mutex<State>) {
    match host.schedule_task(1, PARSE_TOKEN) {
        Ok(id) => {
            if let Ok(mut guard) = state.lock() {
                guard.parse_task = Some(id);
            }
        }
        Err(_) => {
            // 排不上也没关系：server_tick 那条通道照常推进
            if let Ok(mut guard) = state.lock() {
                guard.parse_task = None;
            }
        }
    }
}

/// 推进解析状态机；返回 true 表示本 tick 仍在解析（调用方应让出搭建逻辑）。
fn drive_loading(host: &mut dyn ServerHost, state: &Mutex<State>) -> bool {
    let taken = {
        let mut guard = state.lock().unwrap();
        guard.loading.take()
    };
    let Some(mut loading) = taken else {
        return false;
    };
    loading.ticks += 1;
    let marker = loading.marker();
    if marker == loading.last_marker {
        loading.stall += 1;
    } else {
        loading.stall = 0;
        loading.last_marker = marker;
    }
    if loading.stall > STALL_LIMIT {
        tell(
            host,
            state,
            &format!(
                "{} 解析卡住了（{} tick 没有进展），已中止。方便的话把 latest.log 发我看看",
                loading.name, loading.stall
            ),
        );
        return false;
    }
    let mut finished: Option<Plan> = None;
    let mut error: Option<String> = None;
    let stage = std::mem::replace(&mut loading.stage, LoadingStage::Empty);

    let mut next_stage = match stage {
        LoadingStage::Parse(mut parser) => {
            let mut budget = PARSE_BUDGET;
            match parser.step(&mut budget) {
                Ok(true) => match parser.take() {
                    Some(structure) => {
                        tell(
                            host,
                            state,
                            &format!(
                                "{} 解析完成（{}×{}×{}），正在整理方块…",
                                loading.name, structure.size[0], structure.size[1],
                                structure.size[2]
                            ),
                        );
                        let (rot, mirror) = {
                            let guard = state.lock().unwrap();
                            guard.players.get(&loading.owner).map(|d| (d.rot, d.mirror)).unwrap_or((0, false))
                        };
                        LoadingStage::Plan(Box::new(PlanBuild::new(host, &loading.name, structure, rot, mirror)))
                    }
                    None => {
                        error = Some("解析没有结果".to_string());
                        LoadingStage::Empty
                    }
                },
                Ok(false) => LoadingStage::Parse(parser),
                Err(err) => {
                    error = Some(format!("{} 解析失败：{err}", loading.name));
                    LoadingStage::Empty
                }
            }
        }
        LoadingStage::Plan(mut build) => {
            if build.step(PLAN_BUDGET) {
                let plan = build.finish();
                if plan.total == 0 {
                    error = Some("这个投影里没有可放置的方块".to_string());
                } else {
                    finished = Some(plan);
                }
                LoadingStage::Empty
            } else {
                LoadingStage::Plan(build)
            }
        }
        LoadingStage::Empty => LoadingStage::Empty,
    };

    if let Some(plan) = finished {
        let source = plan.source.clone();
        let (size, total, skipped) = (plan.size, plan.total, plan.skipped);
        let plan_arc = Arc::new(plan);
        let restored = {
            let mut guard = state.lock().unwrap();
            let data = guard.data_mut(loading.owner);
            data.pending = Some(plan_arc.clone());
            data.need_cache = None;
            match guard.restore.take() {
                Some(s) if s.owner == loading.owner && s.source == source => Some(s),
                Some(s) => { guard.restore = Some(s); None }
                None => None,
            }
        };
        if let Some(saved) = restored {
            if saved.building && saved.total > 0 && saved.next_layer <= saved.valid_last_layer {
                let creative = host.player(loading.owner)
                    .and_then(|p| p.is_creative(host)).unwrap_or(false);
                let consume = !creative;
                let last = saved.valid_last_layer.min(plan_arc.layers.len().saturating_sub(1));
                let required = needed_between_layers(&plan_arc, saved.next_layer, last);
                let left = required.clone();
                let mut guard = state.lock().unwrap();
                guard.job = Some(Job {
                    owner: loading.owner,
                    plan: plan_arc,
                    dimension: saved.dimension,
                    origin: saved.origin,
                    next_layer: saved.next_layer,
                    layer_cursor: saved.layer_cursor,
                    run_offset: saved.run_offset,
                    placed: saved.placed,
                    total: saved.total,
                    valid_last_layer: last,
                    forced_chunks: HashSet::new(),
                    consume,
                    waiting: false,
                    stall: 0,
                    wait_ticks: 0,
                    chunk_pause: false,
                    auto_unload: true,
                    slow: false,
                    slow_clock: 0,
                    required,
                    left,
                });
                drop(guard);
                tell_to(host, state, loading.owner, &format!(
                    "[投影] 已恢复上次搭建进度：{}（已铺 {}/{} 格），继续自动搭建",
                    source, saved.placed, saved.total
                ));
            }
        }
        tell(
            host,
            state,
            &format!(
                "已载入 {}：{}×{}×{}，{} 格{}",
                source,
                size[0],
                size[1],
                size[2],
                total,
                if skipped > 0 {
                    format!("（跳过 {skipped} 格）")
                } else {
                    String::new()
                }
            ),
        );
        // 生存模式载入后就把材料清单亮出来，开工前也能对着补料
        let creative = host
            .player(loading.owner)
            .and_then(|player| player.is_creative(host))
            .unwrap_or(false);
        if !creative {
            state.lock().unwrap().panel_owners.insert(loading.owner);
            let panel = panel_state(host, state, loading.owner);
            if let Some(player) = host.player(loading.owner) {
                hud::send(host, player, &panel);
            }
        }
        // 菜单「自动放置」请求：投影准备好后立刻在指定落点/指定层开工
        let (auto_req, chest_radius) = {
            let mut guard = state.lock().unwrap();
            let data = guard.data_mut(loading.owner);
            (data.auto_req.take(), std::mem::take(&mut data.auto_chest_radius))
        };
        if let Some((origin, only_layer, slow)) = auto_req {
            let mut message = start_build(
                host,
                state,
                loading.owner,
                None,
                Some(origin),
                only_layer,
                slow,
            );
            if chest_radius > 0 {
                let found = bind_chests_radius(host, state, loading.owner, chest_radius);
                message = format!("已检测附近 {chest_radius} 格内 {found} 个箱子；{message}");
            }
            tell_to(host, state, loading.owner, &message);
            let bad = ["缺", "不在", "超出", "已经", "还没", "取不到", "放不下", "没有"]
                .iter()
                .any(|word| message.contains(word));
            reply_owner(host, loading.owner, message, bad, false);
        }
        // 材料清单请求：解析完后把统计推给客户端
        let want_mats = {
            let mut guard = state.lock().unwrap();
            let data = guard.data_mut(loading.owner);
            let want = data.mat_req;
            data.mat_req = false;
            want
        };
        if want_mats {
            push_materials(host, state, loading.owner);
        }
        // 菜单还开着就直接翻到搭建页，省得再点一次
        let still_open = state
            .lock()
            .unwrap()
            .ui
            .get(&loading.owner)
            .is_some_and(|ui| ui.window > 0);
        if still_open {
            open_page(host, state, loading.owner, 1);
        }
        return false;
    }

    if let Some(err) = error {
        tell_to(host, state, loading.owner, &err);
        state.lock().unwrap().loading = None;
        return false;
    }

    if matches!(next_stage, LoadingStage::Empty) {
        state.lock().unwrap().loading = None;
        return false;
    }

    // 进度提示：第一步立刻报一次，之后每 2 秒一次
    if loading.ticks == 1 || loading.ticks % PROGRESS_TICKS == 0 {
        let text = match &next_stage {
            LoadingStage::Parse(parser) => parser.progress(),
            LoadingStage::Plan(build) => build.progress(),
            LoadingStage::Empty => String::new(),
        };
        if !text.is_empty() {
            tell_to(host, state, loading.owner, &format!("{}：{text}", loading.name));
        }
    }

    loading.stage = std::mem::replace(&mut next_stage, LoadingStage::Empty);
    state.lock().unwrap().loading = Some(loading);
    true
}

/// 建筑落点：默认铺在玩家面前，也可以选择以玩家为中心
fn place_origin(
    host: &mut dyn ServerHost,
    uuid: u128,
    plan: &Plan,
    position: [f64; 3],
    centered: bool,
) -> [i32; 3] {
    let size = plan.size;
    let base = [
        position[0].floor() as i32,
        position[1].floor() as i32,
        position[2].floor() as i32,
    ];
    // 投影顶部/底部可能有透明空气边：让最低的实心层落在玩家脚底高度，而不是被空气边抬起来
    let floor_y = base[1] - plan.first_layer as i32;
    if centered {
        return [base[0] - size[0] / 2, floor_y, base[2] - size[2] / 2];
    }
    // 以你面向的方向为前方，把建筑放到身前的空地上，绝不套在你身上
    let facing = host
        .player(uuid)
        .and_then(|player| player.entity().view_vector(host))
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
        base[axis] - size[axis].max(1) - 1
    };
    // 默认整栋放在身前一侧，不以玩家为中心左右摊开
    origin[side] = base[side];
    origin
}

fn forceload_command(dimension: &str, verb: &str, area: [i32; 4]) -> String {
    format!(
        "execute in {dimension} run forceload {verb} {} {} {} {}",
        area[0], area[1], area[2], area[3]
    )
}

/// 释放本任务动态 force-load 的区块：按区块包围盒每 16×16 区块发一条 remove。
fn release_forceload(
    host: &mut dyn ServerHost,
    dimension: &str,
    chunks: &HashSet<[i32; 2]>,
) {
    if chunks.is_empty() {
        return;
    }
    let mut min_cx = i32::MAX;
    let mut min_cz = i32::MAX;
    let mut max_cx = i32::MIN;
    let mut max_cz = i32::MIN;
    for &[cx, cz] in chunks {
        min_cx = min_cx.min(cx);
        min_cz = min_cz.min(cz);
        max_cx = max_cx.max(cx);
        max_cz = max_cz.max(cz);
    }
    let mut cz = min_cz;
    while cz <= max_cz {
        let z2 = (cz + 15).min(max_cz);
        let mut cx = min_cx;
        while cx <= max_cx {
            let x2 = (cx + 15).min(max_cx);
            let area = [cx * 16, cz * 16, x2 * 16 + 15, z2 * 16 + 15];
            let _ = host
                .commands()
                .run_command(&forceload_command(dimension, "remove", area));
            cx = x2 + 1;
        }
        cz = z2 + 1;
    }
}

/// 扫描落点处实际需要放置的方块（与世界里同状态的格子视为已经满足，不计材料）
/// 投影过大时不做全量扫描，返回 None 让调用方退回按层静态清单。
///
/// 0.7.3：上限从 300,000 降到 1,500。每一次 `level.block_state` 都是一次
/// wasm→宿主边界调用，8 万多格的投影（如 208×57×176 的 YAMS 仓库）逐格读
/// 要十几万次调用，必然超过宿主单次 100 ms 预算，钩子在半路被 epoch 掐断——
/// 表现就是「已载入」后点开始搭建没反应 / 材料清单一直不出来。改为超过 1,500
/// 格直接按投影静态清单算材料（不做「地里本来就有」的逐格比对）。
const EFFECTIVE_SCAN_LIMIT: u64 = 1500;
fn split_material_cost(cost:u32,inv:u32,chest:u32)->Option<(u32,u32)>{
    let first=cost.min(inv);let second=cost-first;
    (second<=chest).then_some((first,second))
}
#[test]fn actual_material_sources_never_allocate_partial_double_slab(){
    assert_eq!(split_material_cost(2,1,0),None);
    assert_eq!(split_material_cost(2,0,1),None);
    assert_eq!(split_material_cost(2,1,1),Some((1,1)));
    assert_eq!(split_material_cost(2,2,4),Some((2,0)));
    assert_eq!(split_material_cost(2,0,2),Some((0,2)));
    assert_eq!(split_material_cost(1,1,0),Some((1,0)));
}
fn plan_cell_cost(host:&dyn Host,plan:&Plan,block:u16,actual:Option<BlockState>)->u32{
    let target=plan.palette[block as usize];
    if actual==Some(target){return 0}
    let unit=plan.unit_costs[block as usize];
    if unit==2 && let Some(state)=actual && state.block()==target.block() &&
        let (Some(wanted),Some(have))=(host.block_state_string(target),host.block_state_string(state)){
        return client::double_slab_cost(&wanted,&have)
    }
    unit
}
fn effective_required(
    host: &dyn ServerHost,
    dimension: &str,
    plan: &Plan,
    origin: [i32; 3],
    layer_first: usize,
    layer_last: usize,
) -> Option<HashMap<ItemKey, u64>> {
    if plan.total > EFFECTIVE_SCAN_LIMIT {
        return None;
    }
    let level = host.level(dimension)?;
    let mut needed: HashMap<ItemKey, u64> = HashMap::new();
    let last = layer_last.min(plan.layers.len().saturating_sub(1));
    for (layer_idx, layer) in plan.layers.iter().enumerate().take(last + 1).skip(layer_first) {
        let y = layer_idx as i32 + origin[1];
        for run in layer {
            let Some(Some(item)) = plan.items.get(run.block as usize).copied() else {
                continue;
            };
            let Some(&target) = plan.palette.get(run.block as usize) else {
                continue;
            };
            for off in 0..i32::from(run.len) {
                let pos = [
                    i32::from(run.x) + off + origin[0],
                    y,
                    i32::from(run.z) + origin[2],
                ];
                // block_state 在区块没加载时会返回 None，直接当作「不在世界里 / 需要放」，
                // 少调一次 is_loaded，边界调用次数减半。
                let actual=level.block_state(host,pos);
                if actual==Some(target){continue;}
                *needed.entry(item).or_insert(0) += u64::from(plan_cell_cost(host,plan,run.block,actual));
            }
        }
    }
    Some(needed)
}

/// 不访问世界的材料合计：只统计指定层范围里会铺的方块。
fn needed_between_layers(
    plan: &Plan,
    layer_first: usize,
    layer_last: usize,
) -> HashMap<ItemKey, u64> {
    let mut needed: HashMap<ItemKey, u64> = HashMap::new();
    let last = layer_last.min(plan.layers.len().saturating_sub(1));
    for layer in plan.layers.iter().take(last + 1).skip(layer_first) {
        for run in layer {
            if let Some(Some(item)) = plan.items.get(run.block as usize).copied() {
                *needed.entry(item).or_insert(0) += u64::from(run.len)*u64::from(plan.unit_costs[run.block as usize]);
            }
        }
    }
    needed
}

fn total_between_layers(plan: &Plan, layer_first: usize, layer_last: usize) -> u64 {
    let last = layer_last.min(plan.layers.len().saturating_sub(1));
    plan.layers
        .iter()
        .take(last + 1)
        .skip(layer_first)
        .flat_map(|layer| layer.iter())
        .map(|run| u64::from(run.len))
        .sum()
}

/// 按玩家的「替换 / 忽略」设置复制一份 Plan：忽略的方块从各层移除，替换的方块换状态和材料。
fn apply_overrides(
    host: &mut dyn ServerHost,
    plan: &Arc<Plan>,
    overrides: &HashMap<String, String>,
    ignored: &HashSet<String>,
) -> Arc<Plan> {
    let air_item = Identifier::parse("minecraft:air")
        .ok()
        .and_then(|id| host.item_key(&id));
    let mut palette = plan.palette.clone();
    let mut items = plan.items.clone();
    let mut unit_costs=plan.unit_costs.clone();
    let mut labels = plan.labels.clone();
    let raw = plan.raw.clone();
    let mut drop_palette: Vec<bool> = vec![false; palette.len()];
    for i in 0..palette.len() {
        let Some(orig) = raw.get(i) else {
            continue;
        };
        if ignored.contains(orig) {
            drop_palette[i] = true;
            continue;
        }
        if let Some(replacement) = overrides.get(orig)
            && !replacement.is_empty()
            && let Some(state) = host.block_state_id(replacement)
        {
            palette[i] = state;
            unit_costs[i]=if host.block_state_string(state).is_some_and(|s|client::is_double_slab(&s)){2}else{1};
            items[i] = block_item_key(host, state, air_item);
            labels[i] = replacement.trim_start_matches("minecraft:").to_string();
        }
    }
    let mut layers: Vec<Vec<litematic::Run>> = Vec::with_capacity(plan.layers.len());
    let mut needed: HashMap<ItemKey, u64> = HashMap::new();
    let mut total = 0u64;
    for layer in &plan.layers {
        let kept: Vec<litematic::Run> = layer
            .iter()
            .copied()
            .filter(|run| !drop_palette.get(run.block as usize).copied().unwrap_or(false))
            .collect();
        for run in &kept {
            total += u64::from(run.len);
            if let Some(Some(item)) = items.get(run.block as usize).copied() {
                *needed.entry(item).or_insert(0) += u64::from(run.len)*u64::from(unit_costs[run.block as usize]);
            }
        }
        layers.push(kept);
    }
    let first_layer = layers.iter().position(|l| !l.is_empty()).unwrap_or(plan.first_layer);
    let last_layer = layers
        .iter()
        .rposition(|l| !l.is_empty())
        .unwrap_or(plan.last_layer);
    Arc::new(Plan {
        source: plan.source.clone(),
        palette,
        items,
        unit_costs,
        labels,
        raw,
        needed,
        layers,
        size: plan.size,
        first_layer,
        last_layer,
        total,
        skipped: plan.skipped,
    })
}

/// Clip the real occupied layer span to the current dimension. The saved
/// origin is never moved when continuing a partially built schematic.
fn build_height(origin:i32,first:usize,last:usize,min_y:i32,height:i32,allow_shift:bool)->Option<(i32,usize,usize)>{
    if height<=0||first>last{return None}
    let low=i64::from(min_y);let high=low+i64::from(height)-1;
    let first=i64::try_from(first).ok()?;let last=i64::try_from(last).ok()?;
    let mut y=i64::from(origin);
    if allow_shift&&y.checked_add(last)?>high{y=high.checked_sub(last)?;}
    let a=first.max(low.checked_sub(y)?);let b=last.min(high.checked_sub(y)?);
    if a>b||a<0{return None}
    Some((i32::try_from(y).ok()?,usize::try_from(a).ok()?,usize::try_from(b).ok()?))
}
#[test]fn one_click_preserves_partly_built_origin_and_clips_only_world_height(){
    assert_eq!(build_height(310,0,19,-64,384,false),Some((310,0,9)));
    assert_eq!(build_height(-70,0,19,-64,384,false),Some((-70,6,19)));
    assert_eq!(build_height(330,0,19,-64,384,false),None);
    assert_eq!(build_height(310,0,19,-64,384,true),Some((300,0,19)));
    assert_eq!(build_height(64,0,19,-64,384,false),Some((64,0,19)));
}
fn start_build(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    uuid: u128,
    anchor: Option<[i32; 3]>,
    fixed_origin: Option<[i32; 3]>,
    only_layer: Option<usize>,
    slow: bool,
) -> String {
    if let Some(loading) = state.lock().unwrap().loading.as_ref() {
        return format!("{} 还在解析中，等提示“已载入”再开工", loading.name);
    }
    let (plan, overrides, ignored) = {
        let guard = state.lock().unwrap();
        let Some(plan) = guard.pending_of(uuid) else {
            return "还没载入投影".to_string();
        };
        let data = guard.data(uuid);
        (
            plan,
            data.map(|d| d.overrides.clone()).unwrap_or_default(),
            data.map(|d| d.ignored.clone()).unwrap_or_default(),
        )
    };
    let plan = if overrides.is_empty() && ignored.is_empty() {
        plan
    } else {
        apply_overrides(host, &plan, &overrides, &ignored)
    };
    if plan.total == 0 {
        return "替换/忽略之后没有可放置的方块".to_string();
    }
    // 换维度/换世界留下的旧任务先清掉，否则它会一直挡住新的搭建
    let stale = {
        let dimension_now = host.dimension().to_string();
        let mut guard = state.lock().unwrap();
        let is_stale = guard
            .job
            .as_ref()
            .is_some_and(|job| job.dimension != dimension_now);
        if is_stale {
            guard.job.take()
        } else {
            None
        }
    };
    if let Some(job) = stale {
        release_forceload(host, &job.dimension, &job.forced_chunks);
        if let Some(player) = host.player(job.owner) {
            hud::hide(host, player);
        }
    }

    // 有任务在等 → 先查材料，够了才继续
    let resume = {
        let mut guard = state.lock().unwrap();
        match guard.job.as_mut() {
            Some(job) if job.waiting&&job.owner==uuid&&job.plan.source==plan.source&&fixed_origin.is_none_or(|o|o==job.origin) => {
                job.waiting = false;
                job.stall = 0;
                job.wait_ticks = 0;
                job.chunk_pause = false;
                // 期间换了游戏模式就按现在的模式算：创造模式直接免料
                job.consume = !host
                    .player(job.owner)
                    .and_then(|player| player.is_creative(host))
                    .unwrap_or(false);
                Some((
                    job.owner,
                    job.placed,
                    job.total,
                ))
            }
            Some(_) => {
                return "已经有任务在跑（同服一次只跑一个）：等它暂停后点「继续」，或让发起者点「取消任务」"
                    .to_string();
            }
            None => None,
        }
    };

    // Resume against live world cells and materials. A cached aggregate
    // can be stale after the player manually finished another portion.
    if let Some((owner,placed,total))=resume{
        if let Some(player)=host.player(owner){hud::hide(host,player);}
        return format!("继续搭建：{placed} / {total} 格（按实际方块状态和材料继续）");
    }

    let _ = slow;
    let creative = host
        .player(uuid)
        .and_then(|player| player.is_creative(host))
        .unwrap_or(false);
    let consume = !creative;

    let dimension = host.dimension().to_string();
    let mut origin = match fixed_origin {
        Some(fixed) => fixed,
        None => {
            let live = host
                .player(uuid)
                .and_then(|player| player.entity().position(host));
            let position = match (live, anchor) {
                (Some(position), _) => position,
                (None, Some(anchor)) => [
                    anchor[0] as f64 + 0.5,
                    anchor[1] as f64,
                    anchor[2] as f64 + 0.5,
                ],
                (None, None) => return "取不到你的坐标".to_string(),
            };
            let centered = state.lock().unwrap().centered_of(uuid);
            place_origin(host, uuid, &plan, position, centered)
        }
    };
    let mut height_notice = String::new();
    let mut layer_first = plan.first_layer;
    let mut layer_last = plan.last_layer;

    // 按投影里实际有方块的层来算高度（忽略上下透明的空气边）。
    // 顶部超出当前维度最高处时整体下移；如果投影本身比维度高度还高（例如 384 格高的
    // 投影进下界 256 高），不再直接拒绝，而是把超出世界上下限的层裁掉，能放的部分照常铺。
    if let Some(level) = host.level(&dimension)
        && let Some((min_y, height)) = level.height(host)
    {
        let Some((y,first,last))=build_height(origin[1],plan.first_layer,plan.last_layer,min_y,height,fixed_origin.is_none())else{
            return format!("投影实际占用层与当前世界高度（y {}~{}）没有交集，请重新定位",min_y,i64::from(min_y)+i64::from(height)-1);
        };
        if y!=origin[1] {height_notice=format!("；已自动调整初始落点 Y 至 {y}");}
        origin[1]=y;
        layer_first=first;layer_last=last;
        let dropped=(first-plan.first_layer)+(plan.last_layer-last);
        if dropped>0{height_notice.push_str(&format!("；保留原落点，跳过世界高度之外的 {dropped} 层"));}
    }

    if let Some(only) = only_layer {
        if only < layer_first || only > layer_last {
            return format!(
                "第 {} 层不在可搭建范围（y 层 {}~{}）内",
                only, layer_first, layer_last
            );
        }
        layer_first = only;
        layer_last = only;
    }
    let total = total_between_layers(&plan, layer_first, layer_last);
    // 世界里本来就一致的方块（例如地狱基岩层）不需要再放，也不计材料。
    // 0.7.3：创造模式不扣材料，不需要为材料清单逐格读世界（大投影会超 100 ms
    // 预算）；生存模式也只在投影不超过 EFFECTIVE_SCAN_LIMIT 时才逐格比对。
    let required = if consume {
        effective_required(host, &dimension, &plan, origin, layer_first, layer_last)
            .unwrap_or_else(|| needed_between_layers(&plan, layer_first, layer_last))
    } else {
        needed_between_layers(&plan, layer_first, layer_last)
    };

    // The job itself inspects each loaded cell and consumes only actual
    // missing materials. An upper-bound material estimate for large
    // schematics must never reject continuing a half-built structure.
    let layers = layer_last.saturating_sub(layer_first) + 1;

    let plan_left: HashMap<ItemKey, u64> =
        required.iter().map(|(key, need)| (*key, *need)).collect();
    let mut guard = state.lock().unwrap();
    guard.panel_owners.remove(&uuid);
    guard.job = Some(Job {
        owner: uuid,
        plan,
        dimension,
        origin,
        next_layer: layer_first,
        layer_cursor: 0,
        run_offset: 0,
        placed: 0,
        total,
        valid_last_layer: layer_last,
        forced_chunks: HashSet::new(),
        consume,
        waiting: false,
        stall: 0,
        wait_ticks: 0,
        chunk_pause: false,
        auto_unload: only_layer.is_none(),
        slow: false,
        slow_clock: 0,
        required,
        left: plan_left,
    });
    let force_area = {
        if let Some(job) = guard.job.as_ref() {
            let x1 = job.origin[0].div_euclid(16);
            let z1 = job.origin[2].div_euclid(16);
            let x2 = (job.origin[0] + job.plan.size[0].max(1) - 1).div_euclid(16);
            let z2 = (job.origin[2] + job.plan.size[2].max(1) - 1).div_euclid(16);
            Some(([x1, z1], [x2, z2], job.dimension.clone()))
        } else {
            None
        }
    };
    if let Some((c1, c2, dimension)) = force_area {
        if let Some(job) = guard.job.as_mut() {
            job.forced_chunks.insert(c1);
            job.forced_chunks.insert(c2);
        }
        drop(guard);
        // 开工时一次性把整片投影覆盖的区块全部 force-load，避免每 tick 只加载一个区块卡慢
        let _ = host.commands().run_command(&forceload_command(
            &dimension,
            "add",
            [c1[0] * 16, c1[1] * 16, c2[0] * 16, c2[1] * 16],
        ));
    } else {
        drop(guard);
    }
    persist_job(host, state);
    if let Some(player) = host.player(uuid) {
        hud::hide(host, player);
    }
    // 立刻推一次 0% 面板，创造模式一两秒铺完时也能看到进度
    push_panel(host, state, uuid);
    if consume {
        format!("开始搭建（跳过已完成方块，材料不足时暂停）：{} 格 / {} 层{}", total, layers, height_notice)
    } else {
        format!("开始搭建（创造模式，直接生成）：{} 格 / {} 层{}", total, layers, height_notice)
    }
}

/// 扫描玩家周围的容器并整体替换绑定
fn bind_chests(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    uuid: u128,
    anchor: Option<[i32; 3]>,
) -> String {
    let live = host
        .player(uuid)
        .and_then(|player| player.entity().position(host));
    let position = match (live, anchor) {
        (Some(position), _) => position,
        (None, Some(anchor)) => [
            anchor[0] as f64 + 0.5,
            anchor[1] as f64,
            anchor[2] as f64 + 0.5,
        ],
        (None, None) => return "取不到你的坐标".to_string(),
    };
    let dimension = host
        .player(uuid)
        .and_then(|player| player.dimension(host))
        .map(|dimension| dimension.to_string())
        .unwrap_or_else(|| host.dimension().to_string());
    let found = scan_chests(host, &dimension, position, true);
    let count = found.len();
    state.lock().unwrap().data_mut(uuid).chests = found;
    if count == 0 {
        "附近 5 格内没找到容器：把箱子放在自己身边，走近再点一次".to_string()
    } else {
        let want: Option<HashMap<ItemKey, i32>> = state
            .lock()
            .unwrap()
            .pending_of(uuid)
            .map(|plan| plan.needed.iter().map(|(key, need)| (*key, *need as i32)).collect());
        let kinds = match want {
            Some(want) => {
                chest_counts(host, &dimension, &state.lock().unwrap().chests_of(uuid), &want).len()
            }
            None => 0,
        };
        if state.lock().unwrap().pending_of(uuid).is_none() {
            format!("已绑定 {count} 个容器（周围 5 格内）；载入投影后清单会算上箱子里的材料")
        } else if kinds == 0 {
            format!("已绑定 {count} 个容器，但里面还没有本投影需要的材料（清单目前只有背包）")
        } else {
            format!("已绑定 {count} 个容器，箱内已读到 {kinds} 种所需材料，清单「已有」已含箱子")
        }
    }
}

/// 玩家身体占了哪些方块格（闭区间）
fn player_cells(host: &mut dyn ServerHost, player: PlayerRef) -> Option<([i32; 3], [i32; 3])> {
    let bounds = player.entity().bounding_box(host)?;
    let min = bounds[0];
    let max = bounds[1];
    Some((
        [
            min[0].floor() as i32,
            min[1].floor() as i32,
            min[2].floor() as i32,
        ],
        [
            (max[0] - 1e-4).floor() as i32,
            (max[1] - 1e-4).floor() as i32,
            (max[2] - 1e-4).floor() as i32,
        ],
    ))
}

/// 背包里每种方块物品有多少
fn inventory_counts(host: &mut dyn ServerHost, owner: u128) -> HashMap<ItemKey, i32> {
    let mut have: HashMap<ItemKey, i32> = HashMap::new();
    if let Some(player) = host.player(owner)
        && let Some(slots) = player.inventory_slots(host)
    {
        for (slot, stack) in slots {
            if slot > 35 || stack.count() == 0 {
                continue;
            }
            *have.entry(stack.item()).or_insert(0) += stack.count() as i32;
        }
    }
    have
}

/// 背包 + 已绑定取料箱，一共能凑出多少
fn available_counts(
    host: &mut dyn ServerHost,
    owner: u128,
    dimension: &str,
    chests: &[[i32; 3]],
    plan: &Plan,
) -> HashMap<ItemKey, i32> {
    let mut have = inventory_counts(host, owner);
    if !chests.is_empty() {
        let want: HashMap<ItemKey, i32> = plan
            .needed
            .iter()
            .map(|(key, need)| (*key, *need as i32))
            .collect();
        for (key, count) in chest_counts(host, dimension, chests, &want) {
            *have.entry(key).or_insert(0) += count;
        }
    }
    have
}

fn label_for(plan: &Plan, key: ItemKey) -> String {
    plan.labels
        .get(
            plan.items
                .iter()
                .position(|item| item == &Some(key))
                .unwrap_or(0),
        )
        .cloned()
        .unwrap_or_else(|| "方块".to_string())
}

/// 材料是否齐；不齐就给出缺料说明（生存模式一律先查，够才准开工）
fn shortage_report(
    plan: &Plan,
    need: &HashMap<ItemKey, u64>,
    have: &HashMap<ItemKey, i32>,
) -> Option<String> {
    let mut missing: Vec<(String, i32, i32)> = Vec::new();
    for (key, want) in need {
        let owned = have.get(key).copied().unwrap_or(0);
        let want = *want as i32;
        if owned < want {
            missing.push((label_for(plan, *key), owned, want));
        }
    }
    if missing.is_empty() {
        return None;
    }
    missing.sort_by_key(|(_, owned, need)| owned - need);
    let mut text = format!("材料不够，先不开工（缺 {} 种）", missing.len());
    for (label, owned, need) in missing.iter().take(5) {
        text.push_str(&format!("\n{label} {owned}/{need}"));
    }
    if missing.len() > 5 {
        text.push_str(&format!("\n…还有 {} 种", missing.len() - 5));
    }
    text.push_str("\n\n补齐背包或取料箱后再点开始（不铺半成品）");
    Some(text)
}

fn stop_build(host: &mut dyn ServerHost, state: &Mutex<State>, uuid: u128) -> String {
    let job = {
        let mut guard = state.lock().unwrap();
        guard.panel_owners.remove(&uuid);
        if let Some(owner) = guard.job.as_ref().map(|job| job.owner) {
            guard.panel_owners.remove(&owner);
            if let Some(data) = guard.players.get_mut(&owner) {
                data.need_cache = None;
            }
        }
        guard.job.take()
    };
    let Some(job) = job else {
        return "现在没有在搭".to_string();
    };
    release_forceload(host, &job.dimension, &job.forced_chunks);
    write_active(host, &SavedActive {
        owner: job.owner,
        source: job.plan.source.clone(),
        origin: job.origin,
        layer: -1,
        building: false,
        next_layer: 0, layer_cursor: 0, run_offset: 0, placed: 0,
        total: job.total, valid_last_layer: job.valid_last_layer,
        dimension: job.dimension.clone(),
    });
    {
        let mut guard = state.lock().unwrap();
        guard.last_panel.remove(&job.owner);
        guard.panel_hide_at.remove(&job.owner);
    }
    if let Some(player) = host.player(job.owner) {
        hud::hide(host, player);
    }
    format!(
        "已中止：{} 放了 {} / {} 格",
        job.plan.source, job.placed, job.total
    )
}

/// 某个物品对应的原始方块串（客户端用它查图标）
fn raw_for_item(plan: &Plan, key: ItemKey) -> String {
    plan.items
        .iter()
        .position(|item| item == &Some(key))
        .and_then(|index| plan.raw.get(index))
        .cloned()
        .unwrap_or_else(|| "minecraft:stone".to_string())
}

/// 一个待铺的方块位置：第 layer 层第 run 段的第 off 格。
#[derive(Clone, Copy)]
struct Work {
    layer: usize,
    run: usize,
    off: u32,
}

/// 从 (layer, run_idx, offset) 开始数出最多 limit 个方块位置，以及这批要哪些材料。
fn collect_runs(
    plan: &Plan,
    mut layer: usize,
    mut cursor: usize,
    mut offset: u32,
    last_layer: usize,
    limit: usize,
) -> (Vec<Work>, usize, usize, u32) {
    let mut positions: Vec<Work> = Vec::with_capacity(limit.min(4096));
    let max_layer = last_layer.min(plan.layers.len().saturating_sub(1));
    while layer <= max_layer {
        let runs = &plan.layers[layer];
        while cursor < runs.len() {
            let run = runs[cursor];
            let len = u32::from(run.len);
            let mut off = offset;
            while off < len {
                if positions.len() >= limit {
                    return (positions, layer, cursor, off);
                }
                positions.push(Work { layer, run: cursor, off });
                off += 1;
            }
            cursor += 1;
            offset = 0;
        }
        layer += 1;
        cursor = 0;
        offset = 0;
    }
    (positions, layer, cursor, offset)
}

/// 把进度往前推 n 个方块（真的写进去了才算）
fn advance(job: &mut Job, work: &[Work], n: usize) {
    if n == 0 || work.is_empty() {
        return;
    }
    let n = n.min(work.len());
    let w = work[n - 1];
    let runs = &job.plan.layers[w.layer];
    let run_len = u32::from(runs[w.run].len);
    if w.off + 1 < run_len {
        job.next_layer = w.layer;
        job.layer_cursor = w.run;
        job.run_offset = w.off + 1;
    } else if w.run + 1 < runs.len() {
        job.next_layer = w.layer;
        job.layer_cursor = w.run + 1;
        job.run_offset = 0;
    } else {
        job.next_layer = w.layer + 1;
        job.layer_cursor = 0;
        job.run_offset = 0;
    }
}

fn job_done(job: &Job) -> bool {
    job.next_layer > job.valid_last_layer || job.next_layer >= job.plan.layers.len()
}

/// 一个搭建任务走完最后一步后的收尾。
/// 整栋蓝图（一键搭建 / 扫描箱子 / 指令 build）完工后自动卸载投影：
/// 清掉服务端活动投影、通知客户端清除虚影；单层搭建则保留投影继续用。
fn finish_completed_job(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    job: Job,
    show_final_panel: bool,
) {
    release_forceload(host, &job.dimension, &job.forced_chunks);
    let source = job.plan.source.clone();
    let done_text = if job.auto_unload {
        format!("[投影] {source} 搭建完成，共 {} 格，已自动卸载投影", job.placed)
    } else {
        format!("[投影] {source} 搭建完成，共 {} 格", job.placed)
    };
    if job.auto_unload {
        clear_active(host);
        let mut guard = state.lock().unwrap();
        guard.restore = None;
        guard.panel_owners.remove(&job.owner);
        if let Some(data) = guard.players.get_mut(&job.owner) {
            data.pending = None;
            data.auto_req = None;
            data.auto_chest_radius = 0;
            data.need_cache = None;
        }
        drop(guard);
    } else if !source.is_empty() {
        // 单层搭建完保留预览；下次进入仍能看到虚影，但任务进度清零
        write_active(host, &SavedActive {
            owner: job.owner,
            source: source.clone(),
            origin: job.origin,
            layer: -1,
            building: false,
            next_layer: 0, layer_cursor: 0, run_offset: 0, placed: 0,
            total: job.total, valid_last_layer: job.valid_last_layer,
            dimension: job.dimension.clone(),
        });
    }
    if show_final_panel {
        if let Some(player) = host.player(job.owner) {
            let mut final_panel = state
                .lock()
                .unwrap()
                .last_panel
                .get(&job.owner)
                .cloned()
                .unwrap_or_else(hud::PanelState::hidden);
            if final_panel.total <= 0 {
                final_panel.total = job.placed.min(i32::MAX as u64) as i32;
            }
            final_panel.visible = true;
            final_panel.placed = final_panel.total;
            final_panel.title = format!("搭建进度 100% · {source}");
            final_panel.subtitle = format!("已完成 · 共 {} 格", job.placed);
            hud::send(host, player, &final_panel);
            let mut guard = state.lock().unwrap();
            let at = guard.ticks + 120;
            guard.last_panel.insert(job.owner, final_panel);
            guard.panel_hide_at.insert(job.owner, at);
        }
    } else if let Some(player) = host.player(job.owner) {
        hud::hide(host, player);
    }
    if job.auto_unload {
        // 通知客户端清掉本地虚影并回执 action 22
        reply_action(host, job.owner, 22, &done_text, false);
    }
    tell_to(host, state, job.owner, &done_text);
}

/// 容器读取用的位置句柄（side 为 None：所有朝向的槽位）
fn at_pos(level: LevelRef, pos: [i32; 3]) -> BlockSide {
    BlockSide {
        level,
        pos,
        side: None,
    }
}

/// 从绑定的箱子里取出 `want` 里每种物品需要的量，返回实际取到的
fn pull_chests(
    host: &mut dyn ServerHost,
    dimension: &str,
    chests: &[[i32; 3]],
    want: &HashMap<ItemKey, u32>,
) -> HashMap<ItemKey, u32> {
    let mut got: HashMap<ItemKey, u32> = HashMap::new();
    if chests.is_empty() || want.is_empty() {
        return got;
    }
    let want = want.clone();
    let _ = host.transaction::<(), ()>(|host, tx| {
        let Some(level) = host.level(&dimension) else {
            return Ok(());
        };
        for (key, amount) in &want {
            let mut left = *amount;
            if left == 0 {
                continue;
            }
            let Some(probe) = ItemStack::new(*key, 1) else {
                continue;
            };
            let resource = ItemResource::of(&probe);
            for pos in chests {
                if left == 0 {
                    break;
                }
                let at = at_pos(level, *pos);
                let Some(backend) = backend_mut_of(host) else {
                    break;
                };
                let took = backend.container_extract_kind(at, &resource, left as u64, tx);
                if took > 0 {
                    let took = took.min(left as u64) as u32;
                    *got.entry(*key).or_insert(0) += took;
                    left = left.saturating_sub(took);
                }
            }
        }
        Ok(())
    });
    got
}

/// 把多取的物品塞回箱子（方块没写进去时也一样用它退料）
fn refund_chests(
    host: &mut dyn ServerHost,
    dimension: &str,
    chests: &[[i32; 3]],
    items: &HashMap<ItemKey, u32>,
) {
    if items.is_empty() || chests.is_empty() {
        return;
    }
    let items = items.clone();
    let _ = host.transaction::<(), ()>(|host, tx| {
        let Some(level) = host.level(&dimension) else {
            return Ok(());
        };
        for (key, count) in &items {
            if *count == 0 {
                continue;
            }
            let Some(probe) = ItemStack::new(*key, 1) else {
                continue;
            };
            let resource = ItemResource::of(&probe);
            let mut left = *count as u64;
            for pos in chests {
                if left == 0 {
                    break;
                }
                let at = at_pos(level, *pos);
                let Some(backend) = backend_mut_of(host) else {
                    break;
                };
                let put = backend.container_insert_kind(at, &resource, left, tx);
                left = left.saturating_sub(put);
            }
        }
        Ok(())
    });
}

/// 从背包扣掉 `spend` 里的数量，只写动过的格子
fn spend_inventory(host: &mut dyn ServerHost, player: PlayerRef, spend: &HashMap<ItemKey, u32>) {
    if spend.is_empty() {
        return;
    }
    let Some(slots) = player.inventory_slots(host) else {
        return;
    };
    let mut left = spend.clone();
    let mut changed: Vec<(u32, Option<ItemStack>)> = Vec::new();
    for (slot, stack) in slots {
        if slot > 35 {
            continue;
        }
        let key = stack.item();
        let Some(remaining) = left.get_mut(&key) else {
            continue;
        };
        if *remaining == 0 {
            continue;
        }
        let take = (*remaining).min(stack.count());
        if take == 0 {
            continue;
        }
        *remaining -= take;
        let left_count = stack.count() - take;
        if left_count == 0 {
            // 最后一个也要能扣掉：set_count(0) 会报错，直接清空槽位
            changed.push((slot, None));
        } else {
            let mut stack = stack;
            if stack.set_count(left_count).is_ok() {
                changed.push((slot, Some(stack)));
            }
        }
    }
    for (slot, value) in changed {
        let _ = player.set_inventory_slot(host, slot, value);
    }
}

/// 这个位置是不是容器（箱子/木桶/漏斗/熔炉/潜影盒…）
fn is_container(host: &mut dyn ServerHost, level: LevelRef, pos: [i32; 3]) -> bool {
    backend_of(&*host)
        .and_then(|backend| backend.container_size(at_pos(level, pos)))
        .is_some_and(|size| size > 0)
}

/// 扫玩家周围有哪些容器（箱子、桶、漏斗、潜影盒…），用来当取料箱
fn scan_chests(
    host: &mut dyn ServerHost,
    dimension: &str,
    center: [f64; 3],
    wide: bool,
) -> Vec<[i32; 3]> {
    let Some(level) = host.level(dimension) else {
        return Vec::new();
    };
    let base = [
        center[0].floor() as i32,
        center[1].floor() as i32,
        center[2].floor() as i32,
    ];
    let mut found: Vec<[i32; 3]> = Vec::new();
    let reach = if wide { (5, 3) } else { (4, 2) };
    for dy in -reach.1..=reach.1 {
        for dx in -reach.0..=reach.0 {
            for dz in -reach.0..=reach.0 {
                let pos = [base[0] + dx, base[1] + dy, base[2] + dz];
                if is_container(host, level, pos) {
                    found.push(pos);
                    if found.len() >= 24 {
                        return found;
                    }
                }
            }
        }
    }
    found
}

/// 扫描玩家周围指定水平半径（垂直 ±4 格，最多 64 个）的容器，用来做「附近箱子一键搭建」
fn scan_chests_with_radius(
    host: &mut dyn ServerHost,
    dimension: &str,
    center: [f64; 3],
    radius: i32,
) -> Vec<[i32; 3]> {
    let Some(level) = host.level(dimension) else {
        return Vec::new();
    };
    let base = [
        center[0].floor() as i32,
        center[1].floor() as i32,
        center[2].floor() as i32,
    ];
    let r = radius.clamp(4, 32);
    let vertical = 4;
    let mut found: Vec<[i32; 3]> = Vec::new();
    for dy in -vertical..=vertical {
        for dx in -r..=r {
            for dz in -r..=r {
                let pos = [base[0] + dx, base[1] + dy, base[2] + dz];
                if is_container(host, level, pos) {
                    found.push(pos);
                    if found.len() >= 64 {
                        return found;
                    }
                }
            }
        }
    }
    found
}

/// 重新扫描并覆盖玩家绑定的取料箱，返回找到的箱子数量
fn bind_chests_radius(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    owner: u128,
    radius: i32,
) -> usize {
    let Some(player) = host.player(owner) else { return 0; };
    let Some(pos) = player.entity().position(host) else { return 0; };
    let dimension = player
        .dimension(host)
        .map(|d| d.to_string())
        .unwrap_or_else(|| host.dimension().to_string());
    let found = scan_chests_with_radius(host, &dimension, pos, radius);
    let count = found.len();
    state.lock().unwrap().data_mut(owner).chests = found;
    count
}

/// 箱子里这些物品一共有多少（按「容器里这种物品的总数」直接读，一次一种）
fn chest_counts(
    host: &mut dyn ServerHost,
    dimension: &str,
    chests: &[[i32; 3]],
    want: &HashMap<ItemKey, i32>,
) -> HashMap<ItemKey, i32> {
    let mut have: HashMap<ItemKey, i32> = HashMap::new();
    if chests.is_empty() || want.is_empty() {
        return have;
    }
    let Some(level) = host.level(dimension) else {
        return have;
    };
    // 0.7.3：以前是「投影里每种材料 × 每个箱子」各问一次
    // container_kind_amount，大投影有 500 多种材料时光这一步就是上万次
    // wasm→宿主调用，照样会撞 100 ms 预算。改成每个箱子只逐格读一遍
    // （一个箱子最多几十格），总调用量只跟箱子数量和槽位有关。
    for pos in chests {
        let at = at_pos(level, *pos);
        let Some(size) = backend_of(&*host).and_then(|b| b.container_size(at)) else {
            continue;
        };
        for slot in 0..size {
            let Some(stack) = backend_of(&*host).and_then(|b| b.container_stack(at, slot)) else {
                continue;
            };
            if stack.count() == 0 {
                continue;
            }
            let key = stack.item();
            if want.contains_key(&key) {
                *have.entry(key).or_insert(0) += stack.count() as i32;
            }
        }
    }
    have
}

/// 这个玩家的箱子/材料按哪个维度读：有他的任务就用任务维度，否则用他所在维度
fn view_dimension(host: &mut dyn ServerHost, state: &Mutex<State>, owner: u128) -> String {
    let job_dimension = state
        .lock()
        .unwrap()
        .job
        .as_ref()
        .filter(|job| job.owner == owner)
        .map(|job| job.dimension.clone());
    job_dimension.unwrap_or_else(|| {
        host.player(owner)
            .and_then(|player| player.dimension(host))
            .map(|dimension| dimension.to_string())
            .unwrap_or_else(|| host.dimension().to_string())
    })
}

/// 右侧清单现在要刷给谁：任务主人 + 正在等材料清单的人
fn panel_targets(state: &Mutex<State>) -> HashSet<u128> {
    let guard = state.lock().unwrap();
    let mut targets = guard.panel_owners.clone();
    if let Some(job) = guard.job.as_ref() {
        targets.insert(job.owner);
    }
    targets
}

fn push_panel(host: &mut dyn ServerHost, state: &Mutex<State>, owner: u128) {
    let panel = panel_state(host, state, owner);
    state.lock().unwrap().last_panel.insert(owner, panel.clone());
    if let Some(player) = host.player(owner) {
        hud::send(host, player, &panel);
    }
}

/// 自动同步取料箱：把新出现在建筑附近（没任务时是玩家附近）的容器并进绑定，只增不减
/// 这个容器里有没有本次投影需要的材料（自动同步只收这种箱子，免得误吃别的箱子）
fn holds_needed(
    host: &mut dyn ServerHost,
    dimension: &str,
    pos: [i32; 3],
    needed: &HashMap<ItemKey, u64>,
) -> bool {
    if needed.is_empty() {
        return false;
    }
    let Some(level) = host.level(dimension) else {
        return false;
    };
    let at = at_pos(level, pos);
    let Some(size) = backend_of(&*host).and_then(|backend| backend.container_size(at)) else {
        return false;
    };
    for slot in 0..size {
        let Some(stack) = backend_of(&*host).and_then(|backend| backend.container_stack(at, slot))
        else {
            continue;
        };
        if stack.count() > 0 && needed.contains_key(&stack.item()) {
            return true;
        }
    }
    false
}

fn sync_chests(host: &mut dyn ServerHost, state: &Mutex<State>) -> bool {
    // 每个人各自的取料箱：有任务的围绕建筑中心扫，没开工的围着自己扫
    let (job, idle) = {
        let guard = state.lock().unwrap();
        let job = guard
            .job
            .as_ref()
            .filter(|job| job.waiting)
            .map(|job| {
                (
                    job.owner,
                    [
                        job.origin[0] as f64 + job.plan.size[0] as f64 / 2.0,
                        job.origin[1] as f64 + 1.0,
                        job.origin[2] as f64 + job.plan.size[2] as f64 / 2.0,
                    ],
                    job.plan.needed.clone(),
                    job.dimension.clone(),
                )
            });
        let idle: Vec<(u128, HashMap<ItemKey, u64>)> = guard
            .players
            .iter()
            .filter_map(|(uuid, data)| {
                data.pending
                    .as_ref()
                    .map(|plan| (*uuid, plan.needed.clone()))
            })
            .collect();
        (job, idle)
    };

    let mut requests: Vec<(u128, [f64; 3], HashMap<ItemKey, u64>, String)> = Vec::new();
    if let Some(request) = job {
        requests.push(request);
    }
    for (uuid, needed) in idle {
        let Some(player) = host.player(uuid) else {
            continue;
        };
        let Some(position) = player.entity().position(host) else {
            continue;
        };
        let dimension = player
            .dimension(host)
            .map(|dimension| dimension.to_string())
            .unwrap_or_else(|| host.dimension().to_string());
        requests.push((uuid, position, needed, dimension));
    }

    let mut changed = false;
    for (uuid, center, needed, dimension) in requests {
        if needed.is_empty() {
            continue;
        }
        let found: Vec<[i32; 3]> = scan_chests(host, &dimension, center, false)
            .into_iter()
            .filter(|pos| holds_needed(host, &dimension, *pos, &needed))
            .collect();
        if found.is_empty() {
            continue;
        }
        let mut guard = state.lock().unwrap();
        let data = guard.data_mut(uuid);
        for pos in found {
            if data.chests.len() >= 32 {
                break;
            }
            if !data.chests.contains(&pos) {
                data.chests.push(pos);
                changed = true;
            }
        }
    }
    changed
}

/// 把「每种材料要多少 / 背包里有多少」整理成右侧任务清单
fn panel_state(host: &mut dyn ServerHost, state: &Mutex<State>, owner: u128) -> hud::PanelState {
    let (plan, placed, shown_total, chunk, idle, job_required) = {
        let guard = state.lock().unwrap();
        match guard.job.as_ref().filter(|job| job.owner == owner) {
            Some(job) => (
                job.plan.clone(),
                job.placed,
                job.total,
                job.chunk_pause,
                false,
                Some(job.required.clone()),
            ),
            None => match guard.pending_of(owner) {
                // 没开工（比如材料不够被拒）也照旧给清单
                Some(plan) => {
                    let total = plan.total;
                    (plan, 0, total, false, true, None)
                }
                None => return hud::PanelState::hidden(),
            },
        }
    };
    if idle
        && host
            .player(owner)
            .and_then(|player| player.is_creative(host))
            .unwrap_or(false)
    {
        return hud::PanelState::hidden();
    }
    let required = match job_required {
        Some(required) => required,
        None => {
            let centered = state.lock().unwrap().centered_of(owner);
            let live = host
                .player(owner)
                .and_then(|player| player.entity().position(host));
            match live {
                Some(position) => {
                    let dimension = view_dimension(host, state, owner);
                    let origin = place_origin(host, owner, &plan, position, centered);
                    let cached = state
                        .lock()
                        .unwrap()
                        .data(owner)
                        .and_then(|data| data.need_cache.clone());
                    if let Some((source, dim, cached_origin, needed)) = cached
                        && source == plan.source
                        && dim == dimension
                        && cached_origin == origin
                    {
                        needed
                    } else {
                        let needed = effective_required(
                            host,
                            &dimension,
                            &plan,
                            origin,
                            plan.first_layer,
                            plan.last_layer,
                        )
                        .unwrap_or_else(|| plan.needed.clone());
                        state.lock().unwrap().data_mut(owner).need_cache = Some((
                            plan.source.clone(),
                            dimension,
                            origin,
                            needed.clone(),
                        ));
                        needed
                    }
                }
                None => plan.needed.clone(),
            }
        }
    };

    let chests = state.lock().unwrap().chests_of(owner);
    let chest_dimension = view_dimension(host, state, owner);

    let mut have: HashMap<ItemKey, i32> = HashMap::new();
    if let Some(player) = host.player(owner)
        && let Some(slots) = player.inventory_slots(host)
    {
        for (slot, stack) in slots {
            if slot > 35 || stack.count() == 0 {
                continue;
            }
            *have.entry(stack.item()).or_insert(0) += stack.count() as i32;
        }
    }
    if !chests.is_empty() {
        // 只查背包还不够的材料种类，背包已经够的不用再去问箱子
        let want: HashMap<ItemKey, i32> = required
            .iter()
            .filter(|(key, need)| {
                have.get(key).copied().unwrap_or(0) < **need as i32
            })
            .map(|(key, need)| (*key, *need as i32))
            .collect();
        if !want.is_empty() {
            for (key, count) in chest_counts(host, &chest_dimension, &chests, &want) {
                *have.entry(key).or_insert(0) += count;
            }
        }
    }

    let mut entries: Vec<hud::PanelEntry> = required
        .iter()
        .map(|(key, need)| {
            let label = label_for(&plan, *key);
            hud::PanelEntry {
                item: raw_for_item(&plan, *key),
                label,
                have: have.get(key).copied().unwrap_or(0),
                need: *need as i32,
            }
        })
        .collect();
    // 缺得最多的排前面
    entries.sort_by(|a, b| {
        let a_short = (a.need - a.have).max(0);
        let b_short = (b.need - b.have).max(0);
        b_short.cmp(&a_short).then(b.need.cmp(&a.need))
    });
    entries.truncate(64);

    let short = entries
        .iter()
        .filter(|entry| entry.have < entry.need)
        .count();
    let subtitle = if chunk {
        format!("区块没加载 · 已铺 {placed}/{shown_total} 格")
    } else if idle {
        if short == 0 {
            format!("未开工 · 材料齐了，可以开始（{shown_total} 格）")
        } else {
            format!("未开工 · 缺 {short} 种 / 共 {shown_total} 格")
        }
    } else {
        format!("已铺 {placed}/{shown_total} 格 · 缺 {short} 种")
    };

    let percent = if shown_total > 0 {
        (placed as i64 * 100 / shown_total as i64).clamp(0, 100)
    } else {
        0
    };
    hud::PanelState {
        visible: true,
        title: format!("搭建进度 {}% · {}", percent, plan.source),
        subtitle,
        entries,
        placed: placed.min(i32::MAX as u64) as i32,
        total: shown_total.min(i32::MAX as u64) as i32,
    }
}

// ── 点击处理 ──────────────────────────────────────────────────────────

fn handle_click(module: &LitematicBuilder, host: &mut dyn ServerHost, event: &MenuClickedEvent) {
    let uuid = event.uuid;
    let slot = event.slot;
    if !(0..SLOTS as i32).contains(&slot) {
        return;
    }
    if let Err(message) = gate(host, &module.state, uuid) {
        tell_to(host, &module.state, uuid, &message);
        return;
    }
    let slot = slot as usize;

    let (page, files, offset, has_pending, anchor) = {
        let guard = module.state.lock().unwrap();
        let Some(ui) = guard.ui.get(&uuid) else {
            return;
        };
        if ui.window > 0 && ui.window != event.window {
            return;
        }
        (
            ui.page,
            ui.files.clone(),
            ui.offset,
            guard.data(uuid).is_some_and(|data| data.pending.is_some()),
            ui.anchor,
        )
    };

    let state = &module.state;
    let mut message: Option<String> = None;

    if page == 0 {
        match slot {
            0..=44 => {
                let index = offset + slot;
                if let Some(name) = files.get(index).cloned() {
                    match load(host, state, uuid, &name) {
                        Ok(done) => {
                            // 解析在后台分片跑，完成后自动切到搭建页
                            message = Some(done);
                        }
                        Err(err) => {
                            message = Some(err);
                            refresh_page(host, state, uuid);
                        }
                    }
                }
            }
            45 => {
                if offset >= FILE_SLOTS {
                    state.lock().unwrap().ui.entry(uuid).or_default().offset = offset - FILE_SLOTS;
                    refresh_page(host, state, uuid);
                }
            }
            46 => {
                if files.len() > offset + FILE_SLOTS {
                    state.lock().unwrap().ui.entry(uuid).or_default().offset = offset + FILE_SLOTS;
                    refresh_page(host, state, uuid);
                }
            }
            48 => {
                let files = list_files(host);
                {
                    let mut guard = state.lock().unwrap();
                    let entry = guard.ui.entry(uuid).or_default();
                    entry.files = files;
                    entry.offset = 0;
                }
                refresh_page(host, state, uuid);
            }
            53 => {
                host.close_menu(uuid);
                state.lock().unwrap().ui.remove(&uuid);
            }
            _ => {}
        }
    } else {
        match slot {
            15 => {
                let now = {
                    let mut guard = state.lock().unwrap();
                    let data = guard.data_mut(uuid);
                    data.centered = !data.centered;
                    data.centered
                };
                message = Some(if now {
                    "落点：以你为中心（当心被埋进墙里）".to_string()
                } else {
                    "落点：身前空地（推荐）".to_string()
                });
                refresh_page(host, state, uuid);
            }
            11 => {
                message = Some(bind_chests(host, state, uuid, anchor));
                refresh_page(host, state, uuid);
            }
            12 => {
                let was = {
                    let mut guard = state.lock().unwrap();
                    let data = guard.data_mut(uuid);
                    let was = data.chests.len();
                    data.chests.clear();
                    was
                };
                message = Some(format!("已清空 {was} 个取料箱绑定"));
                refresh_page(host, state, uuid);
            }
            20 => {
                message = Some(start_build(host, state, uuid, anchor, None, None, false));
                host.close_menu(uuid);
                state.lock().unwrap().ui.remove(&uuid);
            }
            22 => {
                message = Some(stop_build(host, state, uuid));
                refresh_page(host, state, uuid);
            }
            24 => refresh_page(host, state, uuid),
            31 => open_page(host, state, uuid, 0),
            49 => {
                if !has_pending {
                    message = Some("先在文件列表里选一个投影".to_string());
                }
            }
            53 => {
                host.close_menu(uuid);
                state.lock().unwrap().ui.remove(&uuid);
            }
            _ => {}
        }
    }

    if let Some(message) = message {
        // 服务器上只回给点按钮的人，别刷所有人
        tell_to(host, state, uuid, &message);
    }
}


// ── 客户端菜单动作：自动放置 / 停止 / 保存当前建筑 ────────────────────

fn reply_owner(host: &mut dyn ServerHost, owner: u128, text: impl Into<String>, bad: bool, refresh: bool) {
    if let Some(player) = host.player(owner) {
        bridge::reply(host, player, text, bad, refresh);
    }
}

fn reply_action(host: &mut dyn ServerHost, owner: u128, action: i32, text: impl Into<String>, bad: bool) {
    if let Some(player) = host.player(owner) {
        bridge::reply_action(host, player, action, text, bad);
    }
}

fn sanitize_save_name(raw: &str) -> String {
    let mut stem: String = raw
        .trim()
        .trim_end_matches(".litematic")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    if stem.is_empty() {
        stem = "saved_build".to_string();
    }
    format!("{stem}.litematic")
}

fn unique_save_name(host: &dyn ServerHost, requested: &str) -> String {
    let base = sanitize_save_name(requested);
    let stem = base.trim_end_matches(".litematic").to_string();
    let exists = |name: &str| -> bool {
        ConfigPath::new(&format!("{DATA_DIR}/{name}"))
            .ok()
            .and_then(|path| host.data_files().stat(&path).ok().flatten())
            .is_some()
    };
    if !exists(&base) {
        return base;
    }
    for n in 2..=9999 {
        let candidate = format!("{stem}_{n}.litematic");
        if !exists(&candidate) {
            return candidate;
        }
    }
    base
}

/// 功能方块（箱子、漏斗、工作台、熔炉、告示牌、门/床等带界面或右键交互的方块）：
/// 不参与手持自动放置/自动发包，留给玩家手动放置，避免反复误触打开界面。
pub(crate) fn is_functional_block(host: &dyn Host, state: BlockState) -> bool {
    let id = state.block().id(host);
    let short = id.strip_prefix("minecraft:").unwrap_or(&id);
    if host.block_states().has_block_entity(state) == Some(true) {
        return true;
    }
    if short.contains("chest") || short.contains("shulker_box") || short.contains("barrel") {
        return true;
    }
    if short.ends_with("_door")
        || short.contains("trapdoor")
        || short.contains("fence_gate")
        || short.ends_with("_button")
        || short.contains("_sign")
        || short.contains("_banner")
        || short.ends_with("_bed")
    {
        return true;
    }
    matches!(
        short,
        "crafting_table" | "anvil" | "chipped_anvil" | "damaged_anvil" | "enchanting_table"
            | "beacon" | "note_block" | "lever" | "loom" | "cartography_table" | "fletching_table"
            | "grindstone" | "smithing_table" | "stonecutter" | "bell" | "respawn_anchor"
            | "cake" | "flower_pot" | "candle_cake" | "command_block" | "chain_command_block"
            | "repeating_command_block" | "structure_block" | "jigsaw" | "lever"
    )
}

/// 统计蓝图中当前世界里已经搭好的方块（按材料物品计数）。
/// 与 start_build 一致：使用当前落点（运行中的任务用任务自己的落点），
/// 替换过的方块按替换后的目标状态比对，忽略的方块不算。
fn built_counts(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    owner: u128,
    plan: &Arc<Plan>,
    overrides: &HashMap<String, String>,
    ignored: &HashSet<String>,
) -> (HashMap<ItemKey, u64>, u64) {
    // 材料清单的「已搭」统计允许更大投影（一次性点击菜单时扫一轮）
    if plan.total > 50000 {
        return (HashMap::new(), 0);
    }
    let dimension = host.dimension().to_string();
    let (job_origin, centered) = {
        let guard = state.lock().unwrap();
        let job_origin = guard
            .job
            .as_ref()
            .filter(|job| job.owner == owner && job.plan.source == plan.source)
            .map(|job| job.origin);
        (job_origin, guard.centered_of(owner))
    };
    let origin = match job_origin {
        Some(origin) => origin,
        None => {
            let live = host
                .player(owner)
                .and_then(|player| player.entity().position(host));
            let Some(position) = live else {
                return (HashMap::new(), 0);
            };
            place_origin(host, owner, plan, position, centered)
        }
    };
    let Some(level) = host.level(&dimension) else {
        return (HashMap::new(), 0);
    };
    let mut cache: HashMap<String, Option<BlockState>> = HashMap::new();
    let mut built: HashMap<ItemKey, u64> = HashMap::new();
    let mut total = 0u64;
    for (layer_idx, layer) in plan.layers.iter().enumerate() {
        let y = layer_idx as i32 + origin[1];
        for run in layer {
            let Some(Some(item)) = plan.items.get(run.block as usize).copied() else {
                continue;
            };
            let Some(&palette_state) = plan.palette.get(run.block as usize) else {
                continue;
            };
            let raw = plan.raw.get(run.block as usize).cloned().unwrap_or_default();
            if ignored.contains(&raw) {
                continue;
            }
            let target = match overrides.get(&raw) {
                Some(replacement) if !replacement.is_empty() => {
                    if let Some(cached) = cache.get(replacement) {
                        *cached
                    } else {
                        let found = host.block_state_id(replacement);
                        cache.insert(replacement.clone(), found);
                        found
                    }
                }
                _ => Some(palette_state),
            };
            let Some(target) = target else { continue; };
            for off in 0..i32::from(run.len) {
                let pos = [
                    i32::from(run.x) + off + origin[0],
                    y,
                    i32::from(run.z) + origin[2],
                ];
                if let Some(actual)=level.block_state(host,pos){
                    let units=plan.unit_costs[run.block as usize];
                    if actual==target {
                        *built.entry(item).or_insert(0)+=u64::from(units);total+=1;
                    }else if units==2&&actual.block()==target.block()&&
                        host.block_state_string(target).zip(host.block_state_string(actual)).is_some_and(|(w,a)|client::double_slab_merge_face(&w,&a).is_some()) {
                        // A single half is one material already present, but not a completed cell.
                        *built.entry(item).or_insert(0)+=1;
                    }
                }
            }
        }
    }
    (built, total)
}

/// 统计当前蓝图的材料清单（需要量、背包+取料箱已有量、是否忽略/替换），并附带可选替换方块。
fn build_material_list(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    owner: u128,
    plan: &Arc<Plan>,
) -> bridge::MatList {
    let (overrides, ignored, chests) = {
        let guard = state.lock().unwrap();
        let data = guard.data(owner);
        (
            data.map(|d| d.overrides.clone()).unwrap_or_default(),
            data.map(|d| d.ignored.clone()).unwrap_or_default(),
            guard.chests_of(owner),
        )
    };
    let dimension = host.dimension().to_string();
    let have_map = available_counts(host, owner, &dimension, &chests, plan);
    let (built_map, _built_total) = built_counts(host, state, owner, plan, &overrides, &ignored);

    // 按蓝图里的基础方块名合并（楼梯朝向等不同状态归成一种材料）
    struct Agg {
        label: String,
        item_key: Option<ItemKey>,
        need: u64,
    }
    let mut order_keys: Vec<String> = Vec::new();
    let mut aggs: HashMap<String, Agg> = HashMap::new();
    for layer in &plan.layers {
        for run in layer {
            let Some(raw) = plan.raw.get(run.block as usize).cloned() else {
                continue;
            };
            let entry = aggs.entry(raw.clone()).or_insert_with(|| {
                order_keys.push(raw.clone());
                Agg {
                    label: plan
                        .labels
                        .get(run.block as usize)
                        .cloned()
                        .unwrap_or_else(|| raw.trim_start_matches("minecraft:").to_string()),
                    item_key: plan.items.get(run.block as usize).copied().flatten(),
                    need: 0,
                }
            });
            entry.need += u64::from(run.len)*u64::from(plan.unit_costs[run.block as usize]);
        }
    }
    let mut rows: Vec<bridge::MatRow> = Vec::new();
    for raw in &order_keys {
        let Some(agg) = aggs.get(raw) else {
            continue;
        };
        if crate::is_air_state(raw) {
            continue;
        }
        let replacement = overrides.get(raw).cloned().unwrap_or_default();
        let is_ignored = ignored.contains(raw);
        let built = if is_ignored {
            0
        } else {
            agg.item_key
                .and_then(|key| built_map.get(&key).copied())
                .unwrap_or(0)
                .min(i32::MAX as u64) as i32
        };
        let have = agg
            .item_key
            .and_then(|key| have_map.get(&key).copied())
            .unwrap_or(0)
            .max(0)
            .saturating_add(built);
        rows.push(bridge::MatRow {
            item: raw.clone(),
            label: agg.label.clone(),
            need: agg.need.min(i32::MAX as u64) as i32,
            have,
            built,
            ignored: is_ignored,
            replacement,
        });
    }
    rows.sort_by(|a, b| {
        b.need
            .cmp(&a.need)
            .then_with(|| a.label.cmp(&b.label))
    });

    // 替换候选：蓝图里已有的材料 + 常用建材
    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates: Vec<bridge::MatRow> = Vec::new();
    let mut push_candidate = |raw: &str, label: String| {
        if raw.is_empty() || !seen.insert(raw.to_string()) {
            return;
        }
        let Some(state_id) = host.block_state_id(raw) else {
            return;
        };
        let item = block_item_key(host, state_id, None);
        let have = item
            .and_then(|key| have_map.get(&key).copied())
            .unwrap_or(0)
            .max(0);
        candidates.push(bridge::MatRow {
            item: raw.to_string(),
            label,
            need: 0,
            have,
            built: 0,
            ignored: false,
            replacement: String::new(),
        });
    };
    for raw in &order_keys {
        if let Some(agg) = aggs.get(raw) {
            push_candidate(raw, agg.label.clone());
        }
    }
    for raw in [
        "minecraft:stone",
        "minecraft:cobblestone",
        "minecraft:dirt",
        "minecraft:stone_bricks",
        "minecraft:deepslate_bricks",
        "minecraft:oak_planks",
        "minecraft:spruce_planks",
        "minecraft:glass",
        "minecraft:white_concrete",
        "minecraft:quartz_block",
        "minecraft:bricks",
        "minecraft:smooth_stone",
    ] {
        push_candidate(raw, raw.trim_start_matches("minecraft:").to_string());
    }

    bridge::MatList {
        source: plan.source.clone(),
        rows,
        candidates,
    }
}

fn push_materials(host: &mut dyn ServerHost, state: &Mutex<State>, owner: u128) {
    let plan = state.lock().unwrap().pending_of(owner);
    let Some(plan) = plan else {
        reply_owner(host, owner, "还没载入蓝图：先加载蓝图再查看材料清单", true, false);
        return;
    };
    let list = build_material_list(host, state, owner, &plan);
    if let Some(player) = host.player(owner) {
        bridge::send_mats(host, player, &list);
    }
}

/// 手持对应方块、准星指着虚影时自动把这 1 格放上去（创造不扣物品，生存扣手持 1 个）。
fn try_auto_place(
    host: &mut dyn ServerHost,
    state: &Mutex<State>,
    owner: u128,
    pos: [i32; 3],
    state_text: &str,
    coords_text: &str,
    allow_functional: bool,
) {
    // 手动（手持右键）放置不再被整栋自动搭建任务挡住：两者可以同时用
    let Some(target) = host.block_state_id(state_text) else {
        return;
    };
    if !allow_functional && is_functional_block(host, target) {
        return;
    }
    let Some(player) = host.player(owner) else {
        return;
    };
    let dimension = host.dimension().to_string();
    let Some(level) = host.level(&dimension) else {
        return;
    };
    // 手持自动放置只放生存触距内（从玩家眼睛到方块中心，原版 4.5 格，服务端留 0.3 格预测误差）
    const AUTO_REACH: f64 = 4.8;
    // 每次请求最多放 1 格，速度由服务端每 4 tick 的节流控制
    const MAX_BATCH: usize = 1;
    let Some(eye) = player.entity().eye_position(host) else {return;};
    let mut requested: Vec<[i32; 3]> = vec![pos];
    if coords_text.len() <= 32768 {
        for part in coords_text.split('|').take(MAX_BATCH * 2) {
            let nums: Vec<i32> = part.split(',').filter_map(|n| n.trim().parse().ok()).collect();
            if nums.len() == 3 {
                let p = [nums[0], nums[1], nums[2]];
                // 只接受准星附近 32 格内的批量坐标，防止异常范围写入
                if (p[0] - pos[0]).abs() <= 32
                    && (p[1] - pos[1]).abs() <= 32
                    && (p[2] - pos[2]).abs() <= 32
                {
                    requested.push(p);
                }
            }
        }
    }
    let mut seen: HashSet<[i32; 3]> = HashSet::new();
    let player_box = player_cells(host, player);
    let mut positions: Vec<[i32; 3]> = Vec::new();
    for p in requested {
        if positions.len() >= MAX_BATCH {
            break;
        }
        if !seen.insert(p) {
            continue;
        }
        if !level.is_loaded(host, p) {
            continue;
        }
        let center=p.map(|v|f64::from(v)+0.5);
        let dist2=(0..3).map(|i|(center[i]-eye[i]).powi(2)).sum::<f64>();
        if !dist2.is_finite() || dist2>AUTO_REACH*AUTO_REACH+1e-6 {continue;}
        if !level.clip(host,eye,center,ClipBlock::Collider,ClipFluid::None)
            .is_some_and(|h|h.miss||h.block==p) {continue;}
        // 同种方块已放下就算放好：漏斗/箱子等朝向状态和蓝图不一致时不再重复放置
        let Some(actual) = level.block_state(host,p) else {continue;};
        if actual==target{continue;}
        let merged=host.block_state_string(actual).and_then(|text|client::double_slab_merge_face(state_text,&text));
        if host.block_states().replaceable(actual)!=Some(true)&&merged.is_none(){continue;}
        if let Some(face)=merged {
            let end=[p[0]as f64+0.5,p[1]as f64+if face==1{0.49}else{0.51},p[2]as f64+0.5];
            let Some(h)=level.clip(host,eye,end,ClipBlock::Outline,ClipFluid::None)else{continue};
            let needed=if face==1{mod_api::BlockFace::Up}else{mod_api::BlockFace::Down};
            if h.miss||h.inside||h.world_border||h.block!=p||h.face!=needed{continue}
        }
        if let Some((min, max)) = player_box
            && p[0] >= min[0]
            && p[0] <= max[0]
            && p[1] >= min[1]
            && p[1] <= max[1]
            && p[2] >= min[2]
            && p[2] <= max[2]
        {
            continue;
        }
        positions.push(p);
    }
    if positions.is_empty() {
        return;
    }
    let air_item = Identifier::parse("minecraft:air")
        .ok()
        .and_then(|id| host.item_key(&id));
    let target_base = state_text
        .split('[')
        .next()
        .unwrap_or(state_text)
        .trim()
        .strip_prefix("minecraft:")
        .unwrap_or(state_text.trim());
    let fluid_bucket = match target_base {
        "water" | "flowing_water" => Some("minecraft:water_bucket"),
        "lava" | "flowing_lava" => Some("minecraft:lava_bucket"),
        _ => None,
    };
    let item = if let Some(bucket) = fluid_bucket {
        Identifier::parse(bucket).ok().and_then(|id| host.item_key(&id))
    } else {
        block_item_key(host, target, air_item)
    };
    let Some(item) = item else {
        return;
    };
    let Some(selected) = player.selected_slot(host) else {
        return;
    };
    let Some(slots) = player.inventory_slots(host) else {
        return;
    };
    let Some((slot, mut stack)) = slots
        .into_iter()
        .find(|(slot, stack)| *slot == selected as u32 && stack.count() > 0)
    else {
        return;
    };
    // 必须手持蓝图里对应的那种方块
    if stack.item() != item {
        return;
    }
    let creative = player.is_creative(host).unwrap_or(false);
    let original_stack=stack.clone();
    let Some(&write_pos)=positions.first() else {return;};
    let Some(previous_state)=level.block_state(host,write_pos) else {return;};
    let actual_text=host.block_state_string(previous_state).unwrap_or_default();
    if previous_state==target || (host.block_states().replaceable(previous_state)!=Some(true)&&client::double_slab_merge_face(state_text,&actual_text).is_none()){return;}
    let unit_cost=client::double_slab_cost(state_text,&actual_text);
    let mut deducted: Option<Option<ItemStack>>=None;
    if !creative && fluid_bucket.is_some() {
        // 放水源/岩浆源消耗桶：手里换成空桶（与原版用水桶/岩浆桶一致）
        let empty = Identifier::parse("minecraft:bucket")
            .ok()
            .and_then(|id| host.item_key(&id));
        let Some(empty) = empty else { return; };
        let Some(empty_stack) = ItemStack::new(empty, 1) else { return; };
        if player.set_inventory_slot(host, slot, Some(empty_stack.clone())).is_err() {
            return;
        }
        deducted=Some(Some(empty_stack));
    } else if !creative {
        let allowed = positions.len().min((stack.count()/unit_cost) as usize);
        positions.truncate(allowed);
        if positions.is_empty() {
            return;
        }
        let left_count = stack.count() - allowed as u32*unit_cost;
        let value = if left_count == 0 {
            // 手持已经是最后 1 个：set_count(0) 会失败，直接用 None 清空槽位
            None
        } else {
            if stack.set_count(left_count).is_err() {
                return;
            }
            Some(stack)
        };
        if player.set_inventory_slot(host, slot, value.clone()).is_err() {
            return;
        }
        deducted=Some(value);
    }
    let runs: Vec<BlockRun> = positions
        .iter()
        .map(|p| BlockRun {
            x: p[0],
            y: p[1],
            z: p[2],
            height: 1,
            surface: None,
            block: 0,
            only: None,
        })
        .collect();
    let edit = BlockEdit {
        palette: vec![target],
        filters: Vec::new(),
        runs,
    };
    let result=host.edit_blocks(&dimension,&edit);
    if !matches!(result,Ok(n) if n>0) {
        // If no block was written, restore only the exact slot we deducted.
        // A changed or stale world/slot is never overwritten during recovery.
        let unchanged=level.block_state(host,write_pos)==Some(previous_state);
        if unchanged && let Some(expected)=deducted {
            let current=player.inventory_slots(host).map(|slots|slots.into_iter().find(|(i,_)|*i==slot).map(|(_,stack)|stack));
            if current==Some(expected){let _=player.set_inventory_slot(host,slot,Some(original_stack));}
        }
        return;
    }
    // 像玩家亲手放置一样：挥一下主手，并在方块位置播放该方块自己的放置音效
    if let Some(living) = host.living(player.entity()) {
        let _ = living.swing(host, Hand::Main, true);
    }
    if let Some(snd) = host.block_states().sound(target) {
        let vol = ((snd.volume + 1.0) * 0.5).clamp(0.1, 1.0);
        let pitch = (snd.pitch * 0.8).clamp(0.5, 2.0);
        let _ = player.play_sound(host, &snd.place, SoundSource::Blocks, vol, pitch);
    }
}

fn process_bridge_requests(host: &mut dyn ServerHost, state: &Mutex<State>) {
    for (owner, req) in bridge::take_queue() {
        match req.action {
            1 => {
                // 自动放置：客户端传落点和当前选择的层（-1=整栋）
                let name = req.name.trim().to_string();
                if name.is_empty() {
                    reply_owner(host, owner, "先加载蓝图再自动放置", true, false);
                    continue;
                }
                let origin = [req.origin_x, req.origin_y, req.origin_z];
                let layer = if req.layer >= 0 {
                    Some(req.layer as usize)
                } else {
                    None
                };
                let loaded_same = state
                    .lock()
                    .unwrap()
                    .pending_of(owner)
                    .filter(|plan| plan.source == name);
                if loaded_same.is_some() {
                    let msg = start_build(host, state, owner, None, Some(origin), layer, req.slow != 0);
                    let bad = msg.contains("还没") || msg.contains("超出") || msg.contains("不在") || msg.contains("缺");
                    reply_owner(host, owner, msg, bad, false);
                } else {
                    state.lock().unwrap().data_mut(owner).auto_req = Some((origin, layer, req.slow != 0));
                    match load(host, state, owner, &name) {
                        Ok(msg) => reply_owner(host, owner, msg, false, false),
                        Err(err) => {
                            state.lock().unwrap().data_mut(owner).auto_req = None;
                            reply_owner(host, owner, err, true, false);
                        }
                    }
                }
            }
            2 => {
                let msg = stop_build(host, state, owner);
                let bad = msg.contains("没有");
                reply_owner(host, owner, msg, bad, false);
            }
            3 => {
                // 保存当前建筑
                let size = [req.size_x, req.size_y, req.size_z];
                if size.iter().any(|s| *s < 1 || *s > 512)
                    || size.iter().map(|s| *s as i64).product::<i64>() > 8_000_000
                {
                    reply_owner(host, owner, "保存范围不合法（每边最多 512 格，总体积不超过 800 万格）", true, false);
                    continue;
                }
                if state.lock().unwrap().save.is_some() {
                    reply_owner(host, owner, "上一份建筑还在扫描保存，等它完成", true, false);
                    continue;
                }
                let name = unique_save_name(&*host, &req.name);
                let volume = (size[0] * size[1] * size[2]) as usize;
                let min = [
                    req.center_x - size[0] / 2,
                    req.center_y - size[1] / 2,
                    req.center_z - size[2] / 2,
                ];
                let job = SaveJob {
                    owner,
                    name: name.clone(),
                    dimension: host.dimension().to_string(),
                    min,
                    size,
                    cursor: 0,
                    grid: vec![0u16; volume],
                    palette: Vec::new(),
                    state_cache: HashMap::new(),
                    total_volume: volume,
                };
                state.lock().unwrap().save = Some(job);
                reply_owner(
                    host,
                    owner,
                    format!(
                        "开始扫描保存区域 {}×{}×{}，稍等…",
                        size[0], size[1], size[2]
                    ),
                    false,
                    false,
                );
            }
            4 => {
                // 请求材料清单：服务端还没这份蓝图就先载入，解析完自动推送
                let name = req.name.trim().to_string();
                if name.is_empty() {
                    reply_owner(host, owner, "先加载蓝图再看材料清单", true, false);
                    continue;
                }
                let loaded_same = state
                    .lock()
                    .unwrap()
                    .pending_of(owner)
                    .is_some_and(|plan| plan.source == name);
                if loaded_same {
                    push_materials(host, state, owner);
                } else {
                    state.lock().unwrap().data_mut(owner).mat_req = true;
                    if let Err(err) = load(host, state, owner, &name) {
                        state.lock().unwrap().data_mut(owner).mat_req = false;
                        reply_owner(host, owner, err, true, false);
                    } else {
                        reply_owner(host, owner, "正在读取蓝图材料清单…", false, false);
                    }
                }
            }
            5 => {
                // 忽略 / 恢复某种材料
                let key = req.target_state.clone();
                if key.is_empty() {
                    continue;
                }
                {
                    let mut guard = state.lock().unwrap();
                    let data = guard.data_mut(owner);
                    if !data.ignored.remove(&key) {
                        data.ignored.insert(key);
                    }
                }
                push_materials(host, state, owner);
            }
            10 => {
                // 附近箱子一键搭建：扫描玩家周围 radius 格内的箱子/木桶/漏斗/潜影盒，
                // 材料（背包+这些箱子）够就直接开工整栋搭建，不够就报缺料
                let name = req.name.trim().to_string();
                if name.is_empty() {
                    reply_owner(host, owner, "先加载蓝图再扫描箱子搭建", true, false);
                    continue;
                }
                let origin = [req.origin_x, req.origin_y, req.origin_z];
                let layer = if req.layer >= 0 { Some(req.layer as usize) } else { None };
                let radius = req.size_x.clamp(4, 32);
                let loaded_same = state
                    .lock()
                    .unwrap()
                    .pending_of(owner)
                    .is_some_and(|plan| plan.source == name);
                if loaded_same {
                    let found = bind_chests_radius(host, state, owner, radius);
                    let message = start_build(host, state, owner, None, Some(origin), layer, false);
                    let full = format!("已检测附近 {radius} 格内 {found} 个箱子；{message}");
                    let bad = ["缺", "不在", "超出", "已经", "还没", "取不到", "放不下", "没有"]
                        .iter()
                        .any(|word| full.contains(word));
                    reply_owner(host, owner, full, bad, false);
                } else {
                    {
                        let mut guard = state.lock().unwrap();
                        let data = guard.data_mut(owner);
                        data.auto_req = Some((origin, layer, false));
                        data.auto_chest_radius = radius;
                    }
                    match load(host, state, owner, &name) {
                        Ok(msg) => reply_owner(host, owner, msg, false, false),
                        Err(err) => {
                            {
                                let mut guard = state.lock().unwrap();
                                let data = guard.data_mut(owner);
                                data.auto_req = None;
                                data.auto_chest_radius = 0;
                            }
                            reply_owner(host, owner, err, true, false);
                        }
                    }
                }
            }
            9 => {
                // 旋转/镜像变更：保存到玩家设置并按新朝向重新载入当前投影
                let name = {
                    let mut guard = state.lock().unwrap();
                    let data = guard.data_mut(owner);
                    data.rot = (req.rot.rem_euclid(4)) as u8;
                    data.mirror = req.mirror != 0;
                    data.pending.as_ref().map(|p| p.source.clone())
                };
                let label = format!("旋转 {}° {}", (req.rot.rem_euclid(4)) * 90, if req.mirror != 0 { "镜像" } else { "原像" });
                if let Some(name) = name {
                    state.lock().unwrap().data_mut(owner).pending = None;
                    match load(host, state, owner, &name) {
                        Ok(msg) => reply_owner(host, owner, format!("{label}：{msg}"), false, false),
                        Err(err) => reply_owner(host, owner, format!("{label}：{err}"), true, false),
                    }
                } else {
                    reply_owner(host, owner, format!("{label} 已设置，下次载入生效"), false, false);
                }
            }
            8 => {
                // 客户端同步当前投影/落点，用于重进存档恢复预览
                if !req.name.is_empty() {
                    let guard = state.lock().unwrap();
                    let busy = guard.job.as_ref().is_some_and(|j| j.owner == owner)
                        || guard.loading.is_some() || guard.want.is_some() || guard.restore.is_some();
                    drop(guard);
                    if !busy {
                        let dimension = host.dimension().to_string();
                        write_active(host, &SavedActive {
                            owner,
                            source: req.name.clone(),
                            origin: [req.origin_x, req.origin_y, req.origin_z],
                            layer: req.layer,
                            building: false,
                            next_layer: 0, layer_cursor: 0, run_offset: 0, placed: 0,
                            total: 0, valid_last_layer: 0,
                            dimension,
                        });
                    }
                }
            }
            22 => {
                // 一键搭建完成、客户端已清掉虚影后回执：再清一次服务端存档状态，
                // 避免客户端延迟到达的 action 8 把刚清掉的活动投影又写回去；
                // 保留 100% 完成面板，让它按原定时间自动收起。
                clear_active(host);
                let mut guard = state.lock().unwrap();
                guard.restore = None;
                guard.panel_owners.remove(&owner);
                if let Some(data) = guard.players.get_mut(&owner) {
                    data.pending = None;
                    data.auto_req = None;
                    data.auto_chest_radius = 0;
                    data.need_cache = None;
                }
            }
            23 => {
                // 卸载投影：停止任务并清掉存档里的恢复记录
                let stopped = stop_build(host, state, owner);
                let _ = stopped;
                clear_active(host);
                {
                    let mut guard = state.lock().unwrap();
                    guard.restore = None;
                    guard.panel_owners.remove(&owner);
                    guard.last_panel.remove(&owner);
                    guard.panel_hide_at.remove(&owner);
                    if let Some(data) = guard.players.get_mut(&owner) {
                        data.pending = None;
                        data.auto_req = None;
                        data.auto_chest_radius = 0;
                        data.need_cache = None;
                    }
                }
                if let Some(player) = host.player(owner) {
                    hud::hide(host, player);
                }
            }
            7 => {
                // 手持对应方块自动放到准星指的虚影格；服务端节流 + 单批 1 格：
                // 客户端本身已限制单请求在途，间隔约 4 tick；服务端按 2 tick 兜底
                // 只丢弃卡顿时积压的多余请求，避免服务器恢复后一次性连放一大片
                let ready = {
                    let mut guard = state.lock().unwrap();
                    let now = guard.ticks;
                    match guard.auto_last.get(&owner).copied() {
                        Some(last) if now.saturating_sub(last) < 2 => false,
                        _ => {
                            guard.auto_last.insert(owner, now);
                            true
                        }
                    }
                };
                if !ready {
                    continue;
                }
                // 个人存档模式下客户端会在坐标前加 F|：允许功能方块自动放置
                let (coords, allow_functional) = match req.replacement.strip_prefix("F|") {
                    Some(rest) => (rest, true),
                    None => (req.replacement.as_str(), false),
                };
                try_auto_place(
                    host,
                    state,
                    owner,
                    [req.origin_x, req.origin_y, req.origin_z],
                    &req.target_state,
                    coords,
                    allow_functional,
                );
            }
            6 => {
                // 替换材料：replacement 为空表示恢复原方块
                let key = req.target_state.clone();
                let replacement = req.replacement.trim().to_string();
                if key.is_empty() {
                    continue;
                }
                if !replacement.is_empty() && host.block_state_id(&replacement).is_none() {
                    reply_owner(host, owner, "这个替换方块在当前版本里不存在", true, false);
                    continue;
                }
                {
                    let mut guard = state.lock().unwrap();
                    let data = guard.data_mut(owner);
                    if replacement.is_empty() {
                        data.overrides.remove(&key);
                    } else {
                        data.ignored.remove(&key);
                        data.overrides.insert(key, replacement);
                    }
                }
                push_materials(host, state, owner);
            }
            20 => {
                // 位置调整：进入灵魂出窍（旁观飞行），记住原游戏模式和身体位置
                {
                    let guard = state.lock().unwrap();
                    if guard.spirit.contains_key(&owner) {
                        drop(guard);
                        reply_action(host, owner, 20, "已经在灵魂出窍调整位置中", false);
                        continue;
                    }
                }
                let Some(player) = host.player(owner) else {
                    reply_action(host, owner, 20, "找不到玩家，无法进入灵魂出窍", true);
                    continue;
                };
                let Some(mode) = player.game_mode(host) else {
                    reply_action(host, owner, 20, "读不到当前游戏模式，无法进入灵魂出窍", true);
                    continue;
                };
                let body_pos = player.entity().position(host).unwrap_or([0.0, 64.0, 0.0]);
                let body_rot = player.entity().rotation(host).unwrap_or([0.0, 0.0]);
                let switched = mode == GameMode::Spectator
                    || player.set_game_mode(host, GameMode::Spectator);
                if !switched {
                    reply_action(host, owner, 20, "切换灵魂出窍失败（可能被其它模组/权限拦截）", true);
                    continue;
                }
                state.lock().unwrap().spirit.insert(owner, (mode, body_pos, body_rot));
                reply_action(
                    host,
                    owner,
                    20,
                    "已进入灵魂出窍：用移动键平移、飞行上/下改高度，对准后点「确认位置」",
                    false,
                );
            }
            21 => {
                // 确认或取消位置调整：恢复原来的游戏模式，并让灵魂回到身体（原位置/朝向）
                let entry = state.lock().unwrap().spirit.remove(&owner);
                let Some((mode, body_pos, body_rot)) = entry else {
                    reply_action(host, owner, 21, "当前不在灵魂出窍调整中", true);
                    continue;
                };
                let Some(player) = host.player(owner) else {
                    continue;
                };
                let _ = player.entity().teleport_to(host, body_pos, Some(body_rot));
                if mode != GameMode::Spectator && !player.set_game_mode(host, mode) {
                    reply_action(host, owner, 21, "位置已确认，但恢复原游戏模式失败，请手动切回", true);
                    continue;
                }
                reply_action(host, owner, 21, "已退出灵魂出窍并恢复游戏模式", false);
            }
            _ => {}
        }
    }
}

/// 每 tick 读少量方块，慢慢把保存区域扫完；完成后 gzip 写 .litematic
fn step_save(host: &mut dyn ServerHost, state: &Mutex<State>) {
    const PER_TICK: usize = 600;
    let job = {
        let mut guard = state.lock().unwrap();
        let Some(job) = guard.save.take() else {
            return;
        };
        job
    };
    let mut job = job;
    let Some(level) = host.level(&job.dimension) else {
        reply_owner(host, job.owner, "当前维度读不到，保存失败", true, false);
        return;
    };
    let sx = job.size[0] as usize;
    let sz = job.size[2] as usize;
    let total = job.total_volume;
    let mut done = 0usize;
    let mut aborted: Option<String> = None;
    while job.cursor < total && done < PER_TICK {
        let idx = job.cursor;
        let x = (idx % sx) as i32;
        let rem = idx / sx;
        let z = (rem % sz) as i32;
        let y = (rem / sz) as i32;
        let pos = [job.min[0] + x, job.min[1] + y, job.min[2] + z];
        let state_id = level.block_state(host, pos);
        let palette_index = match state_id {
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
                                aborted = Some("方块种类太多，超出单区域上限".to_string());
                                break;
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
                // 区块未加载/世界边界外：当作空气，不丢整栋建筑
                if let Some(index) = job.state_cache.values().next().filter(|_| job.palette.first().is_some_and(|s| s == "minecraft:air")) {
                    *index
                } else {
                    let found = job.palette.iter().position(|s| s == "minecraft:air");
                    let index = match found {
                        Some(index) => index as u16,
                        None => {
                            job.palette.push("minecraft:air".to_string());
                            (job.palette.len() - 1) as u16
                        }
                    };
                    index
                }
            }
        };
        job.grid[idx] = palette_index;
        job.cursor += 1;
        done += 1;
    }

    if let Some(reason) = aborted {
        reply_owner(host, job.owner, reason, true, false);
        return;
    }

    if job.cursor < total {
        state.lock().unwrap().save = Some(job);
        return;
    }

    // 扫描完成 → 生成 .litematic
    let bytes = litematic_write::build_litematic(
        &job.name,
        host.server_data_version(),
        job.size,
        &job.palette,
        &job.grid,
    );
    if bytes.is_empty() {
        reply_owner(host, job.owner, "生成投影文件失败", true, false);
        return;
    }
    let relative = format!("{DATA_DIR}/{}", job.name);
    let result = ConfigPath::new(&relative)
        .map_err(|_| "文件名不合法".to_string())
        .and_then(|path| {
            host.data_files()
                .write(&path, &bytes)
                .map_err(|err| format!("写入失败：{err:?}"))
        });
    match result {
        Ok(()) => {
            let msg = format!(
                "已保存 {}（{}×{}×{}，{} KB）到 schematics 目录",
                job.name,
                job.size[0],
                job.size[1],
                job.size[2],
                bytes.len() >> 10
            );
            tell_to(host, state, job.owner, &format!("[投影] {msg}"));
            reply_owner(host, job.owner, msg, false, true);
        }
        Err(err) => {
            reply_owner(host, job.owner, err, true, false);
        }
    }
}

// ── 钩子 ──────────────────────────────────────────────────────────────

#[mod_api::horizon_mod]
impl Hooks for LitematicBuilder {
    fn register(&self, registrar: &mut dyn Registrar, context: &RegistrationContext) {
        hud::register_payload(registrar, context);
        bridge::register_payload(registrar, context);
    }

    /// 注册带原版贴图的虚影方块模型（assets/litematic_builder/models/ghost/*.json）
    fn standalone_models(
        &self,
        _context: &RegistrationContext,
        event: &mut StandaloneModelsEvent<'_>,
    ) {
        for key in ghost_models::GHOST_MODEL_KEYS {
            event.models.push(format!("litematic_builder:ghost/{key}"));
        }
    }

    /// 资源加载完成后解析模型句柄，供世界里的半透明原版方块虚影使用
    fn model_baking_completed(
        &self,
        host: &mut dyn ClientHost,
        _event: &mut ModelBakingCompletedEvent,
    ) {
        let assets = host.render_assets();
        let mut refs: Vec<Option<mod_api::ModelRef>> =
            Vec::with_capacity(ghost_models::GHOST_MODEL_KEYS.len());
        for key in ghost_models::GHOST_MODEL_KEYS {
            let model = Identifier::parse(&format!("litematic_builder:ghost/{key}"))
                .ok()
                .and_then(|id| assets.model(&id).ok());
            refs.push(model);
        }
        client::set_ghost_refs(refs);
    }

    fn register_gui_layers(
        &self,
        _: &RegistrationContext,
        event: &mut RegisterGuiLayersEvent<'_>,
    ) {
        hud::register_layer(event);
    }

    fn gui_layer_draw(&self, host: &dyn ClientHost, event: &mut GuiLayerDrawEvent<'_>) {
        hud::layer_draw(host, event);
    }

    /// 投影菜单画在 HUD 之后：F1 隐藏屏幕按键时菜单仍可见，可在蓝图菜单里按 F1 清屏
    fn gui_render_post(&self, host: &dyn ClientHost, event: &mut GuiRenderPostEvent<'_>) {
        client::gui_render_post(host, event);
    }

    fn touch_input(&self, host: &mut dyn ClientHost, event: &mut TouchInputEvent) -> Flow {
        // Leave native world-map/inventory/file-picker touches to their owner.
        if host.mod_screen().is_some()||host.observed_screen_id().is_some()||!host.playing(){return Flow::Continue}
        // 客户端投影面板优先，其次才是服务端推来的材料清单
        match client::touch(host, event) {
            Flow::Continue => hud::touch(event),
            handled => handled,
        }
    }

    fn mouse_scrolling(&self, host: &mut dyn ClientHost, event: &mut MouseScrollingEvent) -> Flow {
        if host.mod_screen().is_some()||host.observed_screen_id().is_some()||!host.playing(){return Flow::Continue}
        match client::wheel(event) {
            Flow::Continue => hud::wheel(event),
            handled => handled,
        }
    }

    // Do not subscribe a movement-input hook. Current NCLR treats a
    // subscribed listener's false sprint value as explicit suppression,
    // even if that listener makes no edits. This breaks vanilla double-tap
    // and latched sprint outside the old free-camera placement mode.
    fn interaction_key_mapping_triggered(
        &self,
        host: &mut dyn ClientHost,
        event: &mut mod_api::InteractionKeyMappingTriggeredEvent,
    ) -> Flow {
        client::interaction_triggered(host,event)
    }

    fn client_level_load(&self, host: &mut dyn ClientHost, event: &mut ClientLevelLoadEvent<'_>) {
        client::on_client_level_load(host, event.dimension);
    }

    fn client_level_unload(&self, host: &mut dyn ClientHost, event: &mut ClientLevelUnloadEvent<'_>) {
        client::on_client_level_unload(host, event.dimension);
    }

    /// 客户端 tick：本地投影的解析在这里分片推进
    fn client_tick_post(&self, host: &mut dyn ClientHost, event: &mut ClientTickPostEvent) {
        client::tick_hook(host, event);
    }

    /// 世界内全息预览（纯客户端绘制，不改世界）
    fn submit_custom_geometry(&self, host: &dyn ClientHost, event: &mut SubmitCustomGeometryEvent<'_>) {
        client::submit(host, event);
    }

    /// 玩家进服：发一次面板通道作为「服务端已装」的心跳
    fn player_logged_in(&self, host: &mut dyn ServerHost, event: &mut PlayerLoggedInEvent<'_>) {
        if let Some(player) = host.player(event.player) {
            hud::hide(host, player);
        }
        let owner = event.player;
        // 上面的 hud::hide 已经发过一次面板通道，客户端据此判断「服务端装了本模组」
        // 载入失败/刚开档时可能还是空的，玩家登录后读当前存档里的上次投影进度
        if let Some(mut saved) = read_active(host) {
            if saved.owner == owner {
                let same_dim = saved.dimension == host.dimension();
                if !same_dim {
                    saved.building = false;
                }
                {
                    let mut guard = self.state.lock().unwrap();
                    guard.restore = Some(saved.clone());
                    guard.want = Some((owner, saved.source.clone()));
                    guard.want_tries = 0;
                }
                if let Some(player) = host.player(owner) {
                    let msg = if saved.building {
                        format!("已恢复上次投影：{}（继续搭建 {}/{} 格）", saved.source, saved.placed, saved.total)
                    } else {
                        format!("已恢复上次投影：{}", saved.source)
                    };
                    bridge::send_restore(host, player, &saved.source, saved.origin, saved.layer, &msg);
                }
            }
        }
    }

    /// 新开世界/重进存档：上一局残留的任务一律作废，别挡住新的搭建
    fn server_started(&self, _: &mut dyn ServerHost, _: &mut ServerStartedEvent) {
        let mut guard = self.state.lock().unwrap();
        guard.job = None;
        guard.players.clear();
        guard.panel_owners.clear();
        guard.ui.clear();
        guard.restore = None;
        guard.spirit.clear();
    }

    /// 注册指令：只做入口，权限在 run_mod_command 里按 min_level 再卡一次
    fn register_commands(&self, _host: &mut dyn ServerHost, event: &mut RegisterCommandsEvent<'_>) {
        event.commands.push(Command::new("litematic"));
        event.commands.push(Command::new("litematic list"));
        event.commands.push(Command::new("litematic load <file:text>"));
        event.commands.push(Command::new("litematic build"));
        event.commands.push(Command::new("litematic build at <pos:block_pos>"));
        event.commands.push(Command::new("litematic stop"));
        event.commands.push(Command::new("litematic info"));
        event.commands.push(Command::op("litematic perm <level:integer>", 4));
    }

    fn run_mod_command(
        &self,
        host: &mut dyn ServerHost,
        event: &mut RunModCommandEvent<'_>,
    ) -> Flow {
        let literals = &event.command.literals;
        if literals.first().map(String::as_str) != Some("litematic") {
            return Flow::Continue;
        }
        let sub = literals.get(1).map(String::as_str).unwrap_or("info");
        let perm = event.source.permission().level();
        let player_uuid = match event.source {
            CommandSource::Player { player, .. } => Some(player.uuid()),
            _ => None,
        };
        let state = &self.state;

        let message = match sub {
            "perm" => {
                if perm < 4 {
                    "只有 4 级（服主/控制台）才能改权限门槛".to_string()
                } else {
                    match event.command.argument("level") {
                        Some(CommandArgumentValue::Integer(level)) => {
                            let level = (*level).clamp(0, 4) as u8;
                            state.lock().unwrap().min_level = level;
                            format!(
                                "投影搭建门槛已设为 {level} 级（0 = 所有人；服务器上 2 = 管理员）"
                            )
                        }
                        _ => "用法：/litematic perm <0-4>".to_string(),
                    }
                }
            }
            "list" => {
                let files = list_files(host);
                if files.is_empty() {
                    format!(
                        "没找到投影：把 .litematic 放进服务器目录 horizon-mod-data/litematic_builder/{DATA_DIR}/"
                    )
                } else {
                    let mut text = format!("服务器上共 {} 个投影：", files.len());
                    for (index, name) in files.iter().enumerate() {
                        text.push_str(&format!("\n{}. {name}", index + 1));
                    }
                    text.push_str("\n用 /litematic load <文件名或序号> 载入");
                    text
                }
            }
            "load" => {
                let Some(uuid) = player_uuid else {
                    let _ = host.commands().feedback(Text::literal(
                        "/litematic load 要在游戏里以玩家身份执行（控制台没有坐标和背包）",
                    ));
                    return Flow::Cancel;
                };
                if let Err(message) = gate(host, state, uuid) {
                    message
                } else {
                    let Some(CommandArgumentValue::String(wanted)) =
                        event.command.argument("file")
                    else {
                        let _ = host.commands().feedback(Text::literal(
                            "用法：/litematic load <文件名或序号>",
                        ));
                        return Flow::Cancel;
                    };
                    let files = list_files(host);
                    let picked = match wanted.trim().parse::<usize>() {
                        Ok(index) => files.get(index.saturating_sub(1)).cloned(),
                        Err(_) => {
                            let wanted = wanted.trim().to_ascii_lowercase();
                            files
                                .iter()
                                .find(|name| {
                                    let lower = name.to_ascii_lowercase();
                                    lower == wanted
                                        || lower == format!("{wanted}.litematic")
                                        || lower.contains(&wanted)
                                })
                                .cloned()
                        }
                    };
                    match picked {
                        Some(name) => match load(host, state, uuid, &name) {
                            Ok(done) => done,
                            Err(err) => err,
                        },
                        None => format!("没有叫“{wanted}”的投影，先 /litematic list 看看"),
                    }
                }
            }
            "build" => {
                let Some(uuid) = player_uuid else {
                    let _ = host.commands().feedback(Text::literal(
                        "/litematic build 要在游戏里以玩家身份执行（控制台没有坐标和背包）",
                    ));
                    return Flow::Cancel;
                };
                if let Err(message) = gate(host, state, uuid) {
                    message
                } else {
                    let fixed = match event.command.argument("pos") {
                        Some(CommandArgumentValue::BlockPos(pos)) => Some(*pos),
                        _ => None,
                    };
                    start_build(host, state, uuid, None, fixed, None, false)
                }
            }
            "stop" => {
                let job_owner = state.lock().unwrap().job.as_ref().map(|job| job.owner);
                match (job_owner, player_uuid) {
                    (None, _) => "现在没有在搭".to_string(),
                    (Some(owner), Some(uuid)) if owner != uuid && perm < 3 => {
                        "别的玩家的任务，只有 3 级（管理员）以上能中止".to_string()
                    }
                    (Some(_), Some(uuid)) => stop_build(host, state, uuid),
                    (Some(_), None) => stop_build(host, state, 0),
                }
            }
            _ => {
                let info = {
                    let guard = state.lock().unwrap();
                    let min = guard.min_level;
                    let job = guard
                        .job
                        .as_ref()
                        .map(|job| {
                            format!(
                                "正在搭 {}：{} / {} 格",
                                job.plan.source, job.placed, job.total
                            )
                        })
                        .unwrap_or_else(|| "当前没有搭建任务".to_string());
                    let files = guard
                        .players
                        .values()
                        .filter(|data| data.pending.is_some())
                        .count();
                    (min, job, files)
                };
                format!(
                    "{}\n门槛 {}/4 级（/litematic perm <0-4>）· {} 人有待开工投影\n指令：list 列表 / load <文件名或序号> / build 开工 / stop 中止 / info 状态",
                    info.1, info.0, info.2
                )
            }
        };

        let _ = host.commands().feedback(Text::literal(message));
        Flow::Cancel
    }

    /// 玩家掉线：他自己的投影、取料箱、菜单状态都清掉，任务没人看就停
    fn player_logged_out(
        &self,
        host: &mut dyn ServerHost,
        event: &mut PlayerLoggedOutEvent<'_>,
    ) {
        // 灵魂出窍中掉线/退出：先把游戏模式恢复，免得旁观模式被存进玩家存档
        let spirit = self.state.lock().unwrap().spirit.remove(&event.player);
        if let Some((mode, _, _)) = spirit
            && mode != GameMode::Spectator
            && let Some(player) = host.player(event.player)
        {
            let _ = player.set_game_mode(host, mode);
        }
        let job = {
            let mut guard = self.state.lock().unwrap();
            guard.players.remove(&event.player);
            guard.panel_owners.remove(&event.player);
            guard.ui.remove(&event.player);
            if guard
                .loading
                .as_ref()
                .is_some_and(|loading| loading.owner == event.player)
            {
                guard.loading = None;
                guard.parse_task = None;
            }
            if guard
                .job
                .as_ref()
                .is_some_and(|job| job.owner == event.player)
            {
                guard.job.take()
            } else {
                None
            }
        };
        if let Some(job) = job {
            release_forceload(host, &job.dimension, &job.forced_chunks);
        }
    }

    fn menu_clicked(&self, host: &mut dyn ServerHost, event: &mut MenuClickedEvent) {
        handle_click(self, host, event);
    }

    fn scheduled_task(&self, host: &mut dyn ServerHost, event: &mut ScheduledTaskEvent<'_>) {
        // 只认自己排的解析任务；每次到期先摘掉句柄，推进后按需续约
        let mine = self
            .state
            .lock()
            .map(|guard| guard.parse_task.is_some_and(|id| id == event.id))
            .unwrap_or(false);
        if !mine {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.parse_task = None;
        }
        if drive_loading(host, &self.state) {
            arm_parse_task(host, &self.state);
        }
    }

    fn menu_closed(&self, _host: &mut dyn ServerHost, event: &mut MenuClosedEvent) {
        // 只失效当前窗口：切页时旧窗口的关闭事件不能把整个页面状态抹掉
        let mut guard = self.state.lock().unwrap();
        if let Some(ui) = guard.ui.get_mut(&event.uuid) {
            if ui.window == event.window {
                ui.window = -1;
            }
        }
    }

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        if !matches!(
            event.phase,
            ServerTickPhase::ServerTickEnd {
                world_running: true
            }
        ) {
            return;
        }

        // 客户端菜单发来的动作（自动放置 / 停止 / 保存当前建筑）
        process_bridge_requests(host, &self.state);

        // 点选后等着的文件：读盘独占这一 tick，别的事都不做
        if self.state.lock().unwrap().want.is_some() && read_wanted(host, &self.state) {
            return;
        }

        // 投影解析优先：跨 tick 分片推进，解析期间先不做搭建，免得两头抢同一份预算
        if self.state.lock().unwrap().loading.is_some() && drive_loading(host, &self.state) {
            return;
        }

        // 保存当前建筑：增量扫描方块，完成时写 .litematic
        if self.state.lock().unwrap().save.is_some() {
            step_save(host, &self.state);
        }

        let dirs_ok = self.state.lock().unwrap().dirs_ok;
        if !dirs_ok {
            let ok = ensure_data_dir(host);
            let mut guard = self.state.lock().unwrap();
            guard.dirs_ok = ok;
            if guard.job.is_none() {
                return;
            }
        }

        // 计数 + 材料面板刷新 + 取料箱自动同步
        let tick_no = {
            let mut guard = self.state.lock().unwrap();
            guard.ticks = guard.ticks.wrapping_add(1);
            guard.ticks
        };
        if tick_no % 100 == 0 {
            // 每 5 秒扫一次周围容器，新放的箱子自动并进取料箱，不用手动点绑定
            let _ = sync_chests(host, &self.state);
        }
        if tick_no % 20 == 0 {
            persist_job(host, &self.state);
        }
        if tick_no % 20 == 0 {
            // 右侧搭建进度 + 材料清单面板：每秒刷新一次，显示已铺/总数、进度条和缺料
            for owner in panel_targets(&self.state) {
                push_panel(host, &self.state, owner);
            }
        }

        // 到点收起完成面板
        let due: Vec<u128> = {
            let guard = self.state.lock().unwrap();
            guard
                .panel_hide_at
                .iter()
                .filter(|(_, at)| **at <= guard.ticks)
                .map(|(owner, _)| *owner)
                .collect()
        };
        for owner in due {
            self.state.lock().unwrap().panel_hide_at.remove(&owner);
            if let Some(player) = host.player(owner) {
                hud::hide(host, player);
            }
        }
        // 进度一变就推面板（不再只等每 20 tick），创造模式一两 tick 铺完也能看到数字跳
        let changed = {
            let guard = self.state.lock().unwrap();
            guard.job.as_ref().and_then(|job| {
                let last = guard.last_panel.get(&job.owner);
                let need = match last {
                    Some(panel) => {
                        !panel.visible
                            || panel.placed as u64 != job.placed
                            || panel.total as u64 != job.total
                    }
                    None => true,
                };
                need.then_some(job.owner)
            })
        };
        if let Some(owner) = changed {
            push_panel(host, &self.state, owner);
        }

        // 这一 tick 从哪开始铺
        let snapshot = {
            let guard = self.state.lock().unwrap();
            guard.job.as_ref().map(|job| {
                (
                    job.plan.clone(),
                    job.next_layer,
                    job.layer_cursor,
                    job.run_offset,
                    job.origin,
                    job.owner,
                    job.consume,
                    job.dimension.clone(),
                    job.waiting,
                    job.valid_last_layer,
                    job.total,
                    job.slow,
                    job.slow_clock,
                )
            })
        };
        let Some((
            plan,
            start_layer,
            start_cursor,
            start_offset,
            origin,
            owner,
            consume,
            dimension,
            waiting,
            valid_last_layer,
            job_total,
            slow,
            slow_clock,
        )) = snapshot
        else {
            return;
        };

        if waiting {
            let mut guard = self.state.lock().unwrap();
            if let Some(job) = guard.job.as_mut() {
                job.wait_ticks = job.wait_ticks.wrapping_add(1);
            }
            return;
        }

        // 快速批量搭建：不再逐格限速
        let _ = (slow, slow_clock);
        let chests = self.state.lock().unwrap().chests_of(owner);
        let (positions, scan_layer, _, _) = collect_runs(
            &plan,
            start_layer,
            start_cursor,
            start_offset,
            valid_last_layer,
            BLOCKS_PER_TICK,
        );

        // 这一批会写进玩家身体占的格子里就先不动，免得把人埋进墙里
        if let Some(player) = host.player(owner)
            && let Some((min, max)) = player_cells(host, player)
        {
            let hit = positions.iter().any(|work| {
                let run = plan.layers[work.layer][work.run];
                let x = i32::from(run.x) + work.off as i32 + origin[0];
                let y = work.layer as i32 + origin[1];
                let z = i32::from(run.z) + origin[2];
                x >= min[0]
                    && x <= max[0]
                    && y >= min[1]
                    && y <= max[1]
                    && z >= min[2]
                    && z <= max[2]
            });
            if hit {
                let ticks = {
                    let mut guard = self.state.lock().unwrap();
                    match guard.job.as_mut() {
                        Some(job) => {
                            job.wait_ticks = job.wait_ticks.wrapping_add(1);
                            job.wait_ticks
                        }
                        None => return,
                    }
                };
                if ticks % 40 == 1 {
                    tell(
                        host,
                        &self.state,
                        "[投影] 你正挡在要铺的位置上，先走开两步，会自动继续",
                    );
                }
                return;
            }
        }

        if positions.is_empty() {
            let done = {
                let mut guard = self.state.lock().unwrap();
                match guard.job.as_ref() {
                    Some(job) if job_done(job) => guard.job.take(),
                    _ => None,
                }
            };
            if let Some(job) = done {
                finish_completed_job(host, &self.state, job, true);
            }
            return;
        }
        let _ = scan_layer;

        // 先把这一批目标格读一遍：与目标状态本来就一致的格子（例如地狱基岩层）
        // 不需要重写，避免 edit_blocks 只返回“变化数”时被误判成区块未加载。
        let Some(level) = host.level(&dimension) else {
            tell_to(host, &self.state, owner, "[投影] 当前维度不可写，已暂停");
            return;
        };
        let bounds = level.height(host);
        let mut prefix = 0usize;
        let mut needs: Vec<bool> = Vec::with_capacity(positions.len());
        let mut costs:Vec<u32>=Vec::with_capacity(positions.len());
        let mut out_of_bounds: Option<String> = None;
        let mut new_force: Option<[i32; 2]> = None;
        // 0.7.3：同一个区块里连续的很多格只查一次 is_loaded，后面直接 block_state，
        // 把这一批的跨边界调用次数降到最低。
        let mut loaded_chunks: HashSet<[i32; 2]> = HashSet::new();
        for work in positions.iter() {
            let run = plan.layers[work.layer][work.run];
            let pos = [
                i32::from(run.x) + work.off as i32 + origin[0],
                work.layer as i32 + origin[1],
                i32::from(run.z) + origin[2],
            ];
            if let Some((min_y, height)) = bounds {
                let max_y = min_y + height - 1;
                if pos[1] < min_y || pos[1] > max_y {
                    out_of_bounds = Some(format!(
                        "目标位置 y={} 超出当前世界高度（y {}~{}），已暂停；换个落点或取消任务",
                        pos[1], min_y, max_y
                    ));
                    break;
                }
            }
            let chunk = [pos[0] >> 4, pos[2] >> 4];
            if !loaded_chunks.contains(&chunk) {
                if !level.is_loaded(host, pos) {
                    let added = {
                        let mut guard = self.state.lock().unwrap();
                        match guard.job.as_mut() {
                            Some(job) => job.forced_chunks.insert(chunk),
                            None => false,
                        }
                    };
                    if added {
                        new_force = Some(chunk);
                    }
                    break;
                }
                loaded_chunks.insert(chunk);
            }
            if consume {
                let Some(current) = level.block_state(host, pos) else {
                    break;
                };
                let target = plan.palette[run.block as usize];
                needs.push(current != target);
                costs.push(plan_cell_cost(host,&plan,run.block,Some(current)));
            } else {
                // 创造模式不回读每格方块状态：整批直接写，显著减少跨边界调用
                needs.push(true);
                costs.push(0);
            }
            prefix += 1;
        }
        if let Some([cx, cz]) = new_force {
            let area = [cx * 16, cz * 16, cx * 16, cz * 16];
            let _ = host
                .commands()
                .run_command(&forceload_command(&dimension, "add", area));
            if prefix == 0 {
                if let Ok(mut guard) = self.state.lock()
                    && let Some(job) = guard.job.as_mut()
                {
                    job.stall = 0;
                }
                return;
            }
        }
        if let Some(reason) = out_of_bounds {
            {
                let mut guard = self.state.lock().unwrap();
                if let Some(job) = guard.job.as_mut() {
                    job.waiting = true;
                    job.wait_ticks = 0;
                    job.chunk_pause = false;
                }
            }
            tell_to(host, &self.state, owner, &format!("[投影] {reason}"));
            return;
        }
        if prefix == 0 {
            let notice = {
                let mut guard = self.state.lock().unwrap();
                let Some(job) = guard.job.as_mut() else {
                    return;
                };
                job.stall += 1;
                if job.stall >= 100 {
                    job.stall = 0;
                    job.waiting = true;
                    job.wait_ticks = 0;
                    job.chunk_pause = true;
                    Some(format!(
                        "这片区块没加载，已暂停（已铺 {}/{} 格）；走近建筑再点「继续」",
                        job.placed, job.total
                    ))
                } else {
                    None
                }
            };
            if let Some(notice) = notice {
                tell_to(host, &self.state, owner, &notice);
            }
            return;
        }

        // 这一批里真正需要写入（当前状态与投影不同）的方块才要材料。
        let mut need: HashMap<ItemKey, u32> = HashMap::new();
        for index in 0..prefix {
            if !needs[index] {
                continue;
            }
            let work = positions[index];
            let run = plan.layers[work.layer][work.run];
            if let Some(Some(item)) = plan.items.get(run.block as usize).copied() {
                *need.entry(item).or_insert(0) += costs[index];
            }
        }

        // 生存：先花背包，不够再从取料箱里提
        let mut spend: HashMap<ItemKey, u32> = HashMap::new();
        // 从箱子里实际提出来、并且要用掉的量
        let mut taken: HashMap<ItemKey, u32> = HashMap::new();
        let mut pulled: HashMap<ItemKey, u32> = HashMap::new();
        // 每一格用的是背包(true)还是箱子(false)的料，用于部分写入时退料
        let mut sources:Vec<(u32,u32)>=vec![(0,0);prefix];
        let mut allowed = prefix;
        let mut missing = String::new();

        if consume {
            let mut inv: HashMap<ItemKey, u32> = HashMap::new();
            if let Some(player) = host.player(owner)
                && let Some(slots) = player.inventory_slots(host)
            {
                for (slot, stack) in slots {
                    if slot > 35 || stack.count() == 0 {
                        continue;
                    }
                    *inv.entry(stack.item()).or_insert(0) += stack.count();
                }
            }

            // 背包不够的部分先从箱子里提出来
            let mut short: HashMap<ItemKey, u32> = HashMap::new();
            for (key, want) in &need {
                let have = inv.get(key).copied().unwrap_or(0);
                if *want > have {
                    short.insert(*key, *want - have);
                }
            }
            if !short.is_empty() {
                pulled = pull_chests(host, &dimension, &chests, &short);
            }

            // 逐格判断这一 tick 能真铺多少；已存在的同状态方块不需要材料
            let mut inv_left = inv.clone();
            let mut chest_left = pulled.clone();
            allowed = 0;
            for index in 0..prefix {
                if needs[index] {
                    let work = positions[index];
                    let run = plan.layers[work.layer][work.run];
                    if let Some(Some(item)) = plan.items.get(run.block as usize).copied() {
                        let Some((from_inv,from_chest))=split_material_cost(costs[index],inv_left.get(&item).copied().unwrap_or(0),chest_left.get(&item).copied().unwrap_or(0)) else{
                            missing=plan.labels.get(run.block as usize).cloned().unwrap_or_else(||"方块".to_string());break;
                        };
                        if from_inv>0{*inv_left.get_mut(&item).unwrap()-=from_inv;*spend.entry(item).or_insert(0)+=from_inv;}
                        if from_chest>0{*chest_left.get_mut(&item).unwrap()-=from_chest;*taken.entry(item).or_insert(0)+=from_chest;}
                        sources[index]=(from_inv,from_chest);
                    }
                }
                allowed = index + 1;
            }

            // 提多了的退回箱子（只退回真的没用上的量）
            let mut excess: HashMap<ItemKey, u32> = HashMap::new();
            for (key, got) in &pulled {
                let used = taken.get(key).copied().unwrap_or(0);
                if *got > used {
                    excess.insert(*key, *got - used);
                }
            }
            if !excess.is_empty() {
                refund_chests(host, &dimension, &chests, &excess);
            }
        }

        if allowed == 0 {
            let reason = if missing.is_empty() {
                "材料不够了".to_string()
            } else {
                format!("材料不够了，还缺 {missing}")
            };
            let placed = {
                let mut guard = self.state.lock().unwrap();
                match guard.job.as_mut() {
                    Some(job) => {
                        job.waiting = true;
                        job.stall = 0;
                        job.wait_ticks = 0;
                        job.chunk_pause = false;
                        job.placed
                    }
                    None => return,
                }
            };
            tell(
                host,
                &self.state,
                &format!("{reason}（已铺 {placed}/{job_total} 格），补好再点「继续」"),
            );
            return;
        }

        let mut runs: Vec<BlockRun> = Vec::new();
        let mut todo: Vec<usize> = Vec::new();
        let mut fluid_todo: Vec<([i32; 3], String)> = Vec::new();
        for index in 0..allowed {
            if !needs[index] {
                continue;
            }
            let work = positions[index];
            let run = plan.layers[work.layer][work.run];
            let px = i32::from(run.x) + work.off as i32 + origin[0];
            let py = work.layer as i32 + origin[1];
            let pz = i32::from(run.z) + origin[2];
            let raw_block = plan.raw.get(run.block as usize).map(String::as_str).unwrap_or("");
            if is_fluid_state(raw_block) {
                let base = raw_block.split('[').next().unwrap_or(raw_block).trim();
                let fluid_cmd = if base.ends_with("lava") {
                    "minecraft:lava[level=0]"
                } else {
                    "minecraft:water[level=0]"
                };
                fluid_todo.push(([px, py, pz], fluid_cmd.to_string()));
                todo.push(index);
                continue;
            }
            runs.push(BlockRun {
                x: px,
                z: pz,
                y: py,
                height: 1,
                surface: None,
                block: u32::from(run.block),
                only: None,
            });
            todo.push(index);
        }
        let mut applied: Vec<bool> = (0..allowed).map(|index| !needs[index]).collect();
        let solid_todo_count = todo.len() - fluid_todo.len();
        let todo_count = todo.len();

        if solid_todo_count > 0 {
            let edit = BlockEdit {
                palette: plan.palette.clone(),
                filters: Vec::new(),
                runs,
            };
            match host.edit_blocks(&dimension, &edit) {
                Ok(written) => {
                    if written as usize >= solid_todo_count {
                        // 创造模式整批信任宿主已同步写入（已检查区块加载与高度）
                        // 同状态方块不计入 written，不能再逐格回读拖慢整批
                        for &index in &todo {
                            if fluid_todo.iter().any(|(p, _)| {
                                let work = positions[index];
                                let run = plan.layers[work.layer][work.run];
                                *p == [
                                    i32::from(run.x) + work.off as i32 + origin[0],
                                    work.layer as i32 + origin[1],
                                    i32::from(run.z) + origin[2],
                                ]
                            }) {
                                continue;
                            }
                            applied[index] = true;
                        }
                    } else {
                        // 写入数比预期少时回读，确认哪些格子真的生效
                        for &index in &todo {
                            let work = positions[index];
                            let run = plan.layers[work.layer][work.run];
                            let pos = [
                                i32::from(run.x) + work.off as i32 + origin[0],
                                work.layer as i32 + origin[1],
                                i32::from(run.z) + origin[2],
                            ];
                            let target = plan.palette[run.block as usize];
                            if level.block_state(host, pos) == Some(target) {
                                applied[index] = true;
                            }
                        }
                    }
                }
                Err(err) => {
                    let job = self.state.lock().unwrap().job.take();
                    if let Some(job) = job {
                        release_forceload(host, &job.dimension, &job.forced_chunks);
                    }
                    if !taken.is_empty() {
                        refund_chests(host, &dimension, &chests, &taken);
                    }
                    tell(
                        host,
                        &self.state,
                        &format!("[投影] 写入被拒绝，已停止：{err}"),
                    );
                    return;
                }
            }
        }

        // 流体用 setblock 放源方块：由游戏本体处理流体更新，水/岩浆会正常流动
        for (pos, state) in &fluid_todo {
            let cmd = format!(
                "execute in {dimension} run setblock {} {} {} {state}",
                pos[0], pos[1], pos[2]
            );
            let _ = host.commands().run_command(&cmd);
        }
        if !fluid_todo.is_empty() {
            for index in 0..allowed {
                if !needs[index] {
                    continue;
                }
                let work = positions[index];
                let run = plan.layers[work.layer][work.run];
                let raw_block = plan.raw.get(run.block as usize).map(String::as_str).unwrap_or("");
                if is_fluid_state(raw_block) {
                    let pos=[i32::from(run.x)+work.off as i32+origin[0],work.layer as i32+origin[1],i32::from(run.z)+origin[2]];
                    let base=raw_block.split('[').next().unwrap_or(raw_block).trim();
                    let source=if base.ends_with("lava"){"minecraft:lava[level=0]"}else{"minecraft:water[level=0]"};
                    let expected=host.block_state_id(source);
                    applied[index]=expected.is_some()&&level.block_state(host,pos)==expected;
                }
            }
        }

        let advanced = applied.iter().take_while(|done| **done).count();

        if consume {
            // 没写进去的那几格，把料按来源退回去
            let mut back_inv: HashMap<ItemKey, u32> = HashMap::new();
            let mut back_chest: HashMap<ItemKey, u32> = HashMap::new();
            for &index in &todo {
                if applied[index] {
                    continue;
                }
                let work = positions[index];
                let run = plan.layers[work.layer][work.run];
                if let Some(Some(item)) = plan.items.get(run.block as usize).copied() {
                    let (from_inv,from_chest)=sources[index];
                    if from_inv>0{*back_inv.entry(item).or_insert(0)+=from_inv;}
                    if from_chest>0{*back_chest.entry(item).or_insert(0)+=from_chest;}
                }
            }
            for (key, count) in &back_inv {
                if let Some(v) = spend.get_mut(key) {
                    *v = v.saturating_sub(*count);
                }
            }
            for (key, count) in &back_chest {
                if let Some(v) = taken.get_mut(key) {
                    *v = v.saturating_sub(*count);
                }
            }
            if !back_chest.is_empty() {
                refund_chests(host, &dimension, &chests, &back_chest);
            }
            if spend.values().any(|count| *count > 0)
                && let Some(player) = host.player(owner)
            {
                spend_inventory(host, player, &spend);
            }
        }

        let mut notice: Option<String> = None;
        let mut done_job: Option<Job> = None;
        {
            let mut guard = self.state.lock().unwrap();
            let Some(job) = guard.job.as_mut() else {
                return;
            };
            job.placed += advanced as u64;
            if advanced == 0 {
                job.stall += 1;
                if job.stall >= 100 {
                    job.stall = 0;
                    job.waiting = true;
                    job.wait_ticks = 0;
                    job.chunk_pause = true;
                    notice = Some(format!(
                        "这片区块没加载，已暂停（已铺 {}/{} 格）；走近建筑再点「继续」",
                        job.placed, job.total
                    ));
                }
            } else {
                job.stall = 0;
                let plan_ref = job.plan.clone();
                advance(job, &positions, advanced);
                // 落账：真正新铺掉的格子从剩余材料里减掉（原本已存在的同状态格子不计）
                for index in 0..advanced {
                    if !needs[index] {
                        continue;
                    }
                    let work = positions[index];
                    let run = plan_ref.layers[work.layer][work.run];
                    if let Some(Some(item)) = plan_ref.items.get(run.block as usize).copied()
                        && let Some(left) = job.left.get_mut(&item)
                    {
                        *left = left.saturating_sub(u64::from(costs[index]));
                    }
                }
            }

            if notice.is_none() && allowed < prefix {
                // 这一 tick 能铺的都铺了，下一 tick 会没料，直接进暂停
                job.waiting = true;
                job.wait_ticks = 0;
                job.chunk_pause = false;
                let reason = if missing.is_empty() {
                    "材料不够了".to_string()
                } else {
                    format!("材料不够了，还缺 {missing}")
                };
                notice = Some(format!(
                    "{reason}（已铺 {}/{} 格），补好再点「继续」",
                    job.placed, job.total
                ));
            }

            if notice.is_none() && job_done(job) {
                let job = guard.job.take().unwrap();
                guard.panel_owners.remove(&job.owner);
                if let Some(data) = guard.players.get_mut(&job.owner) {
                    data.need_cache = None;
                }
                done_job = Some(job);
            }
        }

        if let Some(job) = done_job {
            finish_completed_job(host, &self.state, job, false);
        }
        if let Some(notice) = notice {
            tell(host, &self.state, &notice);
        }
    }
}
