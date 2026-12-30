//! 右侧材料任务清单：服务端算好发过来，客户端画成一块半透明黑面板。
//!
//! 面板一次显示 10 行（图标 + 名称 + 已有/需要），手指上下拖或滚轮滚动看剩下的材料。

use std::collections::HashMap;
use std::sync::Mutex;

use mod_api::prelude::*;
use mod_api::{
    ClientHost, DrawContext, Flow, GuiLayer, GuiLayerDrawEvent, GuiLayerPlacement, IPayloadContext,
    Identifier, ItemKey, ItemStack, MouseScrollingEvent, PayloadCodec, PayloadId, PlayerRef, RegisterGuiLayersEvent,
    Registrar, RegistrationContext, ServerHost, ToClient, TouchInputEvent,
};

/// HUD 图层 id
pub const LAYER_ID: &str = "litematic_builder:materials";
/// 通道 id
const CHANNEL: &str = "litematic_builder:panel";

/// 一行材料
#[derive(Clone, Debug, PayloadCodec)]
pub struct PanelEntry {
    /// 物品 id，客户端据此画图标
    pub item: String,
    /// 显示名
    pub label: String,
    /// 背包里有多少
    pub have: i32,
    /// 一共需要多少
    pub need: i32,
}

/// 整块面板
#[derive(Clone, Debug, PayloadCodec)]
pub struct PanelState {
    pub visible: bool,
    pub title: String,
    pub subtitle: String,
    pub entries: Vec<PanelEntry>,
    /// 已搭建方块数 / 总方块数（用于进度条）
    pub placed: i32,
    pub total: i32,
}

impl PanelState {
    pub fn hidden() -> Self {
        PanelState {
            visible: false,
            title: String::new(),
            subtitle: String::new(),
            entries: Vec::new(),
            placed: 0,
            total: 0,
        }
    }
}

// ── 客户端状态 ────────────────────────────────────────────────────────

static PANEL: Mutex<Option<PanelState>> = Mutex::new(None);
/// 客户端本地算出来的面板（原版服务器没有服务端推送时用它）
static LOCAL_PANEL: Mutex<Option<PanelState>> = Mutex::new(None);
/// 物品 id → 客户端语言里的名字（只查一次）
static NAMES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
static TOKEN: Mutex<Option<ToClient<PanelState>>> = Mutex::new(None);
/// 上一帧算出的面板矩形（GUI 像素），触摸/滚轮用它判断有没有点在面板上
static RECT: Mutex<[f32; 4]> = Mutex::new([0.0; 4]);
/// 上一次绘制时的 GUI 尺寸
static GUI: Mutex<[f32; 2]> = Mutex::new([0.0; 2]);
/// 滚动位置，单位是行（带小数，拖动更顺）
static SCROLL: Mutex<f32> = Mutex::new(0.0);
/// 面板左上角（GUI 像素）；None = 用默认位置
static POS: Mutex<Option<[f32; 2]>> = Mutex::new(None);
/// 当前手势
static GESTURE: Mutex<Gesture> = Mutex::new(Gesture::None);
/// 面板是否折叠成一条
static COLLAPSED: Mutex<bool> = Mutex::new(false);
/// 方块串 → 物品键，查一次就记住
static KEYS: Mutex<Option<HashMap<String, ItemKey>>> = Mutex::new(None);

// 版面尺寸（GUI 像素）
const ROWS_VISIBLE: usize = 10;
/// 行距：一行只占 9 像素，图标缩到 8
const ROW_H: f32 = 9.0;
const ICON: f32 = 8.0;
const WIDTH: f32 = 172.0;
const TITLE_H: f32 = 20.0;
/// 折叠后的标题条高度
const BAR_H: f32 = 12.0;
const FOOT_H: f32 = 8.0;
const MARGIN: f32 = 3.0;

/// 手指这次按在面板上要做什么
#[derive(Clone, Copy)]
enum Gesture {
    None,
    /// 按在标题条上，还没决定是点（折叠）还是拖（移动）
    Header {
        id: u64,
        start: [f32; 2],
        origin: [f32; 2],
        moved: bool,
    },
    /// 按在列表上，上下滑动翻材料
    Slide { id: u64, last_y: f32 },
}

const BG: u32 = 0xB4000000;
const BG_HEAD: u32 = 0xD0202020;
const BORDER: u32 = 0xFF3A3A3A;
const ACCENT: u32 = 0xFF4CD07A;
const TEXT: u32 = 0xFFFFFFFF;
const TEXT_DIM: u32 = 0xFFA8A8A8;
const OK: u32 = 0xFF6BE58C;
const MISS: u32 = 0xFFFF7070;

/// 注册 HUD 图层（客户端启动时调用一次）
pub fn register_layer(event: &mut RegisterGuiLayersEvent<'_>) {
    event.layers.push(GuiLayer {
        id: LAYER_ID.to_string(),
        placement: GuiLayerPlacement::AboveAll,
    });
}

/// 注册网络通道（两端都会走这里）
pub fn register_payload(registrar: &mut dyn Registrar, _: &RegistrationContext) {
    let mut payloads = registrar.payload_handlers();
    // optional：没装本模组的服务器/客户端也不会因为这条通道被拒绝加入
    let mut view = payloads.registrar("1").optional();
    let token = view.play_to_client_typed(
        PayloadId(CHANNEL.to_string()),
        |value: PanelState, _cx: &mut dyn IPayloadContext| {
            // 收到服务端推来的面板通道 = 服务端也装了本 mod
            crate::client::mark_server_seen();
            let mut panel = PANEL.lock().unwrap();
            let was_visible = panel.as_ref().map(|old| old.visible).unwrap_or(false);
            let visible = value.visible;
            *panel = Some(value);
            // 只有从无到有的时候回到顶部，后面的刷新保留现在的滚动位置
            if visible && !was_visible {
                *SCROLL.lock().unwrap() = 0.0;
            }
            Ok(())
        },
    );
    *TOKEN.lock().unwrap() = Some(token);
}

/// 服务端把面板推给玩家
pub fn send(host: &mut dyn ServerHost, player: PlayerRef, state: &PanelState) {
    let token = TOKEN.lock().unwrap().clone();
    if let Some(token) = token {
        let _ = token.send(host, player, state);
    }
}

/// 收起面板
pub fn hide(host: &mut dyn ServerHost, player: PlayerRef) {
    send(host, player, &PanelState::hidden());
}

/// 服务端是否正在推面板（装了本模组）
pub fn server_live() -> bool {
    PANEL
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|panel| panel.visible)
}

/// 客户端本地面板（原版服务器上也能显示材料清单与搭建进度）
pub fn set_local_panel(state: Option<PanelState>) {
    *LOCAL_PANEL.lock().unwrap() = state;
}

// ── 绘制 ──────────────────────────────────────────────────────────────

pub fn draw(host: &dyn ClientHost, draw: &mut dyn DrawContext) {
    let [w, h] = draw.size();
    *GUI.lock().unwrap() = [w, h];
    // 调整投影位置期间，右侧位置让给调整面板，材料清单暂时隐藏
    if host.mod_screen().is_some()||host.observed_screen_id().is_some()||!host.playing()||crate::client::spirit_active() || !crate::client::material_hud_enabled() {
        *GESTURE.lock().unwrap()=Gesture::None;
        *RECT.lock().unwrap() = [0.0; 4];
        return;
    }

    let panel = PANEL.lock().unwrap().clone().filter(|panel| panel.visible);
    let panel = panel.or_else(|| {
        LOCAL_PANEL
            .lock()
            .unwrap()
            .clone()
            .filter(|panel| panel.visible)
    });
    let Some(panel) = panel else {
        *RECT.lock().unwrap() = [0.0; 4];
        return;
    };
    let rows = panel.entries.len();
    let short = panel
        .entries
        .iter()
        .filter(|entry| entry.have < entry.need)
        .count();

    let offset = clamp_scroll(&panel);
    let first = if rows == 0 { 0 } else { offset + 1 };
    let last = (offset + ROWS_VISIBLE).min(rows);

    if *COLLAPSED.lock().unwrap() {
        // 折叠：只留一条，点它展开，按住可以拖走
        let text = format!("材料清单 {rows} 种·缺{short} ▸");
        let width = (draw.text_width(&text) + 12.0).min(WIDTH);
        let (x, y) = place(
            w,
            h,
            width,
            BAR_H,
            (w - width - MARGIN).max(MARGIN),
            (h - BAR_H) * 0.5 - 10.0,
        );
        *RECT.lock().unwrap() = [x, y, width, BAR_H];
        draw.fill([x, y, width, BAR_H], BG);
        draw.fill([x, y, 2.0, BAR_H], ACCENT);
        draw.fill([x, y, width, 1.0], BORDER);
        draw.fill([x, y + BAR_H - 1.0, width, 1.0], BORDER);
        draw.text(&text, [x + 5.0, y + 2.0], TEXT, true);
        return;
    }

    let shown = rows.min(ROWS_VISIBLE);
    let body_h = (shown as f32 * ROW_H).max(ROW_H);
    let progress = panel.total > 0;
    let bar_h = if progress { 4.0 } else { 0.0 };
    let height = TITLE_H + bar_h + body_h + FOOT_H + 4.0;
    let (x, y) = place(
        w,
        h,
        WIDTH,
        height,
        (w - WIDTH - MARGIN).max(MARGIN),
        ((h - height) * 0.5 - 10.0).max(MARGIN),
    );

    *RECT.lock().unwrap() = [x, y, WIDTH, height];

    // 底板 + 标题条 + 描边
    draw.fill([x, y, WIDTH, height], BG);
    draw.fill([x, y, WIDTH, TITLE_H], BG_HEAD);
    draw.fill([x, y, 2.0, height], ACCENT);
    draw.fill([x, y, WIDTH, 1.0], BORDER);
    draw.fill([x, y + height - 1.0, WIDTH, 1.0], BORDER);
    draw.fill([x + WIDTH - 1.0, y, 1.0, height], BORDER);

    let title = truncate(draw, panel.title.clone(), WIDTH - 20.0);
    draw.text(&title, [x + 5.0, y + 1.0], TEXT, true);
    // 右上角折叠按钮
    draw.text("▾", [x + WIDTH - 11.0, y + 1.0], TEXT_DIM, true);
    let subtitle = truncate(draw, panel.subtitle.clone(), WIDTH - 10.0);
    draw.text(&subtitle, [x + 5.0, y + 10.0], TEXT_DIM, true);
    if progress {
        let frac = (panel.placed.max(0) as f32 / panel.total.max(1) as f32).clamp(0.0, 1.0);
        draw.fill([x + 3.0, y + TITLE_H, WIDTH - 6.0, 2.0], 0x55FFFFFF);
        draw.fill([x + 3.0, y + TITLE_H, (WIDTH - 6.0) * frac, 2.0], 0xFF6BE58C);
    }

    let body_y = y + TITLE_H + bar_h + 1.0;

    for (row, entry) in panel
        .entries
        .iter()
        .enumerate()
        .skip(offset)
        .take(ROWS_VISIBLE)
    {
        let row_y = body_y + (row - offset) as f32 * ROW_H;

        if (row - offset) % 2 == 1 {
            draw.fill([x + 2.0, row_y, WIDTH - 4.0, ROW_H], 0x24FFFFFF);
        }

        let key = resolve_key(host, &entry.item);
        if let Some(key) = key {
            draw.item(key, [x + 3.0, row_y + 0.5], ICON);
        }
        let name = local_name(host, key, &entry.item, &entry.label);

        let need = entry.need.max(0);
        let have = entry.have.max(0);
        let counts = format!("{have}/{need}");
        let counts_w = draw.text_width(&counts);
        let counts_x = x + WIDTH - 4.0 - counts_w;
        draw.text(
            &counts,
            [counts_x, row_y + 0.5],
            if have >= need { OK } else { MISS },
            true,
        );

        let room = counts_x - (x + 13.0) - 2.0;
        let label = truncate(draw, name, room);
        draw.text(&label, [x + 13.0, row_y + 0.5], TEXT, true);
    }

    // 滚动条
    if rows > ROWS_VISIBLE {
        let track_x = x + WIDTH - 1.5;
        let track_h = body_h;
        draw.fill([track_x, body_y, 1.5, track_h], 0x40FFFFFF);
        let thumb_h = (track_h * ROWS_VISIBLE as f32 / rows as f32).max(6.0);
        let max_scroll = (rows - ROWS_VISIBLE) as f32;
        let t = if max_scroll > 0.0 {
            offset as f32 / max_scroll
        } else {
            0.0
        };
        draw.fill(
            [track_x, body_y + (track_h - thumb_h) * t, 1.5, thumb_h],
            0xFFDDDDDD,
        );
    }

    let foot = if rows > ROWS_VISIBLE {
        format!("滑动手上下翻 · {first}-{last}/{rows}")
    } else {
        format!("共 {rows} 种材料")
    };
    let foot = truncate(draw, foot, WIDTH - 10.0);
    draw.text(&foot, [x + 5.0, y + height - FOOT_H + 1.0], TEXT_DIM, true);
}

/// 面板左上角：拖过就用拖到的位置（夹在屏幕里），没拖过用默认位置
fn place(w: f32, h: f32, width: f32, height: f32, default_x: f32, default_y: f32) -> (f32, f32) {
    let mut pos = POS.lock().unwrap();
    let Some(saved) = *pos else {
        return (default_x, default_y);
    };
    let x = saved[0].clamp(0.0, (w - width).max(0.0));
    let y = saved[1].clamp(0.0, (h - height).max(0.0));
    *pos = Some([x, y]);
    (x, y)
}

/// 按可用宽度截断，超出加省略号
fn truncate(draw: &mut dyn DrawContext, text: String, room: f32) -> String {
    if room <= 0.0 {
        return String::new();
    }
    if draw.text_width(&text) <= room {
        return text;
    }
    let mut out: Vec<char> = text.chars().collect();
    while !out.is_empty() {
        out.pop();
        let candidate: String = out.iter().collect::<String>() + "…";
        if draw.text_width(&candidate) <= room {
            return candidate;
        }
    }
    String::new()
}

/// 方块串 → 物品键（客户端）
fn resolve_key(host: &dyn ClientHost, text: &str) -> Option<mod_api::ItemKey> {
    {
        let mut cache = KEYS.lock().unwrap();
        let keys = cache.get_or_insert_with(HashMap::new);
        if let Some(key) = keys.get(text) {
            return Some(*key);
        }
    }
    // 水/岩浆方块没有对应方块物品，block_item 会回退成 minecraft:air；
    // 这里改成对应的桶，图标/名字不会显示成“空气”。
    let base = text.split('[').next().unwrap_or(text).trim();
    let fluid_item = match base.strip_prefix("minecraft:").unwrap_or(base) {
        "water" | "flowing_water" => Some("minecraft:water_bucket"),
        "lava" | "flowing_lava" => Some("minecraft:lava_bucket"),
        _ => None,
    };
    let key = if let Some(id) = fluid_item {
        Identifier::parse(id).ok().and_then(|id| host.item_key(&id))
    } else {
        None
    }
    .or_else(|| {
        host.block_state_id(text)
            .and_then(|state| host.block_item(state.block()))
    })
    .or_else(|| {
        Identifier::parse(text)
            .ok()
            .and_then(|id| host.item_key(&id))
    })?;
    KEYS.lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(text.to_string(), key);
    Some(key)
}

/// 给客户端菜单复用的图标/本地化名查询
pub fn resolve_key_pub(host: &dyn ClientHost, text: &str) -> Option<mod_api::ItemKey> {
    resolve_key(host, text)
}

pub fn local_name_pub(
    host: &dyn ClientHost,
    key: Option<mod_api::ItemKey>,
    id: &str,
    fallback: &str,
) -> String {
    local_name(host, key, id, fallback)
}

/// 客户端语言里的名字，查不到就用服务端给的名字
fn local_name(
    host: &dyn ClientHost,
    key: Option<mod_api::ItemKey>,
    id: &str,
    fallback: &str,
) -> String {
    let Some(key) = key else {
        return fallback.to_string();
    };
    let mut cache = NAMES.lock().unwrap();
    let names = cache.get_or_insert_with(HashMap::new);
    if let Some(name) = names.get(id) {
        return name.clone();
    }
    let name = ItemStack::new(key, 1)
        .map(|stack| host.hover_name(&stack))
        .unwrap_or_default();
    let name = if name.trim().is_empty() {
        fallback.to_string()
    } else {
        name
    };
    names.insert(id.to_string(), name.clone());
    name
}

fn clamp_scroll(panel: &PanelState) -> usize {
    let max = panel.entries.len().saturating_sub(ROWS_VISIBLE) as f32;
    let mut scroll = SCROLL.lock().unwrap();
    *scroll = scroll.clamp(0.0, max);
    scroll.round() as usize
}

// ── 输入 ──────────────────────────────────────────────────────────────

fn inside(x: f32, y: f32) -> bool {
    let rect = *RECT.lock().unwrap();
    rect[2] > 0.0 && x >= rect[0] && x <= rect[0] + rect[2] && y >= rect[1] && y <= rect[1] + rect[3]
}

fn scroll_by(delta_rows: f32) {
    let mut scroll = SCROLL.lock().unwrap();
    *scroll += delta_rows;
}

/// 手指：落在面板上的那根被面板接管——标题条按住拖动位置（轻点折叠/展开），列表上下滑动翻材料
pub fn touch(event: &mut TouchInputEvent) -> Flow {
    if !crate::client::material_hud_enabled(){return Flow::Continue;}
    let [w, h] = *GUI.lock().unwrap();
    let rect = *RECT.lock().unwrap();
    if w <= 0.0 || h <= 0.0 || rect[2] <= 0.0 {
        return Flow::Continue;
    }
    let px = event.point[0] * w;
    let py = event.point[1] * h;

    match event.phase {
        0 => {
            if !inside(px, py) {
                return Flow::Continue;
            }
            let collapsed = *COLLAPSED.lock().unwrap();
            let head = if collapsed { rect[3] } else { TITLE_H };
            *GESTURE.lock().unwrap() = if py <= rect[1] + head {
                Gesture::Header {
                    id: event.id,
                    start: [px, py],
                    origin: [rect[0], rect[1]],
                    moved: false,
                }
            } else {
                Gesture::Slide {
                    id: event.id,
                    last_y: py,
                }
            };
            Flow::Cancel
        }
        1 => {
            let mut gesture = GESTURE.lock().unwrap();
            match *gesture {
                Gesture::Header {
                    id,
                    start,
                    origin,
                    moved,
                } if id == event.id => {
                    let dx = px - start[0];
                    let dy = py - start[1];
                    // 动过 3 像素就算拖动，没动过松手就是点（折叠/展开）
                    if moved || dx.abs() + dy.abs() > 3.0 {
                        let nx = (origin[0] + dx).clamp(0.0, (w - rect[2]).max(0.0));
                        let ny = (origin[1] + dy).clamp(0.0, (h - rect[3]).max(0.0));
                        *POS.lock().unwrap() = Some([nx, ny]);
                        *gesture = Gesture::Header {
                            id,
                            start,
                            origin,
                            moved: true,
                        };
                    }
                    Flow::Cancel
                }
                Gesture::Slide { id, last_y } if id == event.id => {
                    scroll_by((last_y - py) / ROW_H);
                    *gesture = Gesture::Slide { id, last_y: py };
                    Flow::Cancel
                }
                _ => Flow::Continue,
            }
        }
        2 | 3 => {
            let mut gesture = GESTURE.lock().unwrap();
            let flow = match *gesture {
                Gesture::Header { id, moved, .. } if id == event.id => {
                    if event.phase==2&&!moved {
                        let mut collapsed = COLLAPSED.lock().unwrap();
                        *collapsed = !*collapsed;
                    }
                    Flow::Cancel
                }
                Gesture::Slide { id, .. } if id == event.id => Flow::Cancel,
                _ => Flow::Continue,
            };
            if flow==Flow::Cancel{*gesture = Gesture::None;}
            flow
        }
        _ => Flow::Continue,
    }
}

/// 滚轮：在面板上滚就滚列表，不改快捷栏
pub fn wheel(event: &mut MouseScrollingEvent) -> Flow {
    if !crate::client::material_hud_enabled(){return Flow::Continue;}
    if RECT.lock().unwrap()[2] <= 0.0 {
        return Flow::Continue;
    }
    if !inside(event.cursor[0], event.cursor[1]) {
        return Flow::Continue;
    }
    scroll_by(-event.accumulated[1] as f32);
    Flow::Cancel
}

/// 图层绘制入口：只画自己的层
pub fn layer_draw(host: &dyn ClientHost, event: &mut GuiLayerDrawEvent<'_>) {
    if event.layer != LAYER_ID {
        return;
    }
    draw(host, event.draw);
}
