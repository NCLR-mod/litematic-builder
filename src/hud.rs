//! Legacy optional panel transport (hidden handshake only), and material
//! item/name lookup shared by the explicitly opened materials menu.
//! The in-world material HUD and all of its input capture are removed.
use std::collections::HashMap;
use std::sync::Mutex;
use mod_api::prelude::*;
use mod_api::{ClientHost, IPayloadContext, Identifier, ItemKey, ItemStack,
    PayloadCodec, PayloadId, PlayerRef, Registrar, RegistrationContext, ServerHost, ToClient};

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

// Retain the original wire schema and channel so old clients and servers
// still detect the optional mod. Incoming panels are deliberately discarded.
static TOKEN: Mutex<Option<ToClient<PanelState>>> = Mutex::new(None);
static NAMES: Mutex<Option<HashMap<String,String>>> = Mutex::new(None);
static KEYS: Mutex<Option<HashMap<String,ItemKey>>> = Mutex::new(None);

pub fn register_payload(registrar: &mut dyn Registrar, _: &RegistrationContext) {
    let mut payloads = registrar.payload_handlers();
    let mut view = payloads.registrar("1").optional();
    let token = view.play_to_client_typed(
        PayloadId(CHANNEL.to_string()),
        |_value: PanelState, _cx: &mut dyn IPayloadContext| {
            crate::client::mark_server_seen();
            Ok(())
        },
    );
    *TOKEN.lock().unwrap() = Some(token);
}

// Send only a hidden handshake (never a populated on-screen panel).
pub fn hide(host: &mut dyn ServerHost, player: PlayerRef) {
    if let Some(token) = TOKEN.lock().unwrap().clone() {
        let _ = token.send(host, player, &PanelState::hidden());
    }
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


#[test]
fn compatibility_handshake_contains_no_hud_data() {
    let state=PanelState::hidden();
    assert!(!state.visible && state.entries.is_empty() && state.title.is_empty());
    assert_eq!((state.placed,state.total),(0,0));
}
