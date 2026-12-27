//! 客户端菜单 ↔ 服务端动作通道：自动放置、停止、保存当前建筑。

use std::sync::Mutex;

use mod_api::prelude::*;
use mod_api::{
    ClientHost, IPayloadContext, PayloadCodec, PayloadId, PlayerRef, Registrar, RegistrationContext,
    ServerHost, ToClient, ToServer,
};

const CMD_CHANNEL: &str = "litematic_builder:cmd";
const REPLY_CHANNEL: &str = "litematic_builder:reply";
const MAT_CHANNEL: &str = "litematic_builder:mats";

/// 客户端发给服务端的菜单动作。
#[derive(Clone, Debug, PayloadCodec)]
pub struct Request {
    /// 1=自动放置 2=停止放置 3=保存当前建筑 4=请求材料清单 5=忽略/恢复材料 6=替换材料
    /// 7=手持自动放一格 8=同步预览落点 9=旋转/镜像 10=扫描箱子搭建
    /// 20=进入灵魂出窍 21=退出并恢复 22=自动卸载回执 23=卸载投影
    pub action: i32,
    pub name: String,
    /// 材料清单/替换操作的原始方块（如 minecraft:dirt）
    pub target_state: String,
    /// 替换成的方块（空=取消替换）
    pub replacement: String,
    /// 1=逐格慢速搭建（每次只放 1 格，供创造模式测试）
    pub slow: i32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub origin_z: i32,
    /// 自动放置层：-1=整栋；>=0 只放这一层（相对投影的 y 层）
    pub layer: i32,
    pub center_x: i32,
    pub center_y: i32,
    pub center_z: i32,
    pub size_x: i32,
    pub size_y: i32,
    pub size_z: i32,
    /// 旋转（0..3，顺时针 90° 的倍数）与镜像开关
    pub rot: i32,
    pub mirror: i32,
}

impl Default for Request {
    fn default() -> Self {
        Request {
            action: 0,
            name: String::new(),
            target_state: String::new(),
            replacement: String::new(),
            slow: 0,
            origin_x: 0,
            origin_y: 0,
            origin_z: 0,
            layer: -1,
            center_x: 0,
            center_y: 0,
            center_z: 0,
            size_x: 32,
            size_y: 32,
            size_z: 32,
            rot: 0,
            mirror: 0,
        }
    }
}

/// 材料清单的一行（也用于替换候选）。
#[derive(Clone, Debug, PayloadCodec)]
pub struct MatRow {
    /// 方块/物品串，如 minecraft:dirt，客户端据此查图标和本地化名
    pub item: String,
    pub label: String,
    pub need: i32,
    pub have: i32,
    /// 「已有」里来自世界里已经搭好的方块数量
    pub built: i32,
    pub ignored: bool,
    /// 非空表示已替换成这个方块（如 minecraft:stone）
    pub replacement: String,
}

/// 服务端推给客户端材料页的完整数据。
#[derive(Clone, Debug, PayloadCodec)]
pub struct MatList {
    pub source: String,
    pub rows: Vec<MatRow>,
    pub candidates: Vec<MatRow>,
}

/// 服务端回给客户端的一句话结果，更新菜单底部状态。
#[derive(Clone, Debug, PayloadCodec)]
pub struct Reply {
    pub text: String,
    pub bad: bool,
    pub refresh: bool,
    /// 0=普通回话；1=重进世界后恢复上次投影/搭建进度；20/21=灵魂出窍；22=整栋完工自动卸载投影
    pub action: i32,
    pub source: String,
    pub origin_x: i32,
    pub origin_y: i32,
    pub origin_z: i32,
    /// -1=整栋；>=0=只看该层
    pub layer: i32,
}

impl Default for Reply {
    fn default() -> Self {
        Reply {
            text: String::new(),
            bad: false,
            refresh: false,
            action: 0,
            source: String::new(),
            origin_x: 0,
            origin_y: 0,
            origin_z: 0,
            layer: -1,
        }
    }
}

static TO_SERVER: Mutex<Option<ToServer<Request>>> = Mutex::new(None);
static TO_CLIENT: Mutex<Option<ToClient<Reply>>> = Mutex::new(None);
static TO_MAT: Mutex<Option<ToClient<MatList>>> = Mutex::new(None);

/// 服务端待处理的动作队列：(玩家 uuid, 请求)。
/// 负载回调里只入队，真正的世界读写放在 server_tick 里做，避免占用网络/主线程外的预算。
static QUEUE: Mutex<Vec<(u128, Request)>> = Mutex::new(Vec::new());

pub fn register_payload(registrar: &mut dyn Registrar, _: &RegistrationContext) {
    let mut handlers = registrar.payload_handlers();
    let mut outgoing = handlers.registrar("1").optional();
    let up = outgoing.play_to_server_typed::<Request>(
        PayloadId(CMD_CHANNEL.to_string()),
        |req, cx: &mut dyn IPayloadContext| {
            if let Ok(player) = cx.player() {
                QUEUE.lock().unwrap_or_else(|p| p.into_inner()).push((player.uuid(), req));
            }
            Ok(())
        },
    );
    *TO_SERVER.lock().unwrap_or_else(|p| p.into_inner()) = Some(up);

    let mut incoming = handlers.registrar("1").optional();
    let down = incoming.play_to_client_typed::<Reply>(
        PayloadId(REPLY_CHANNEL.to_string()),
        |reply, _cx: &mut dyn IPayloadContext| {
            crate::client::on_server_reply(reply);
            Ok(())
        },
    );
    *TO_CLIENT.lock().unwrap_or_else(|p| p.into_inner()) = Some(down);

    let mut mat = handlers.registrar("1").optional();
    let mats = mat.play_to_client_typed::<MatList>(
        PayloadId(MAT_CHANNEL.to_string()),
        |list, _cx: &mut dyn IPayloadContext| {
            crate::client::on_mat_list(list);
            Ok(())
        },
    );
    *TO_MAT.lock().unwrap_or_else(|p| p.into_inner()) = Some(mats);
}

/// 服务端推送材料清单。
pub fn send_mats(host: &mut dyn ServerHost, player: PlayerRef, list: &MatList) {
    let token = TO_MAT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(token) = token {
        let _ = token.send(host, player, list);
    }
}

/// 客户端发送一个菜单动作。
pub fn send(host: &mut dyn ClientHost, req: &Request) -> bool {
    let token = TO_SERVER.lock().unwrap_or_else(|p| p.into_inner()).clone();
    match token {
        Some(token) => token.send(host, req).is_ok(),
        None => false,
    }
}

/// 服务端回一句话给客户端菜单。
pub fn reply(host: &mut dyn ServerHost, player: PlayerRef, text: impl Into<String>, bad: bool, refresh: bool) {
    let token = TO_CLIENT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(token) = token {
        let _ = token.send(
            host,
            player,
            &Reply {
                text: text.into(),
                bad,
                refresh,
                ..Default::default()
            },
        );
    }
}

/// 带动作编号的回话（如 20=进入灵魂出窍、21=退出），客户端据此处理失败回滚。
pub fn reply_action(host: &mut dyn ServerHost, player: PlayerRef, action: i32, text: impl Into<String>, bad: bool) {
    let token = TO_CLIENT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(token) = token {
        let _ = token.send(
            host,
            player,
            &Reply {
                text: text.into(),
                bad,
                action,
                ..Default::default()
            },
        );
    }
}

/// 取出本 tick 待处理的请求。
pub fn take_queue() -> Vec<(u128, Request)> {
    std::mem::take(&mut *QUEUE.lock().unwrap_or_else(|p| p.into_inner()))
}
/// 玩家重进存档：把上次的投影和落点/层发给客户端恢复本地虚影预览。
pub fn send_restore(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    source: &str,
    origin: [i32; 3],
    layer: i32,
    text: &str,
) {
    let token = TO_CLIENT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(token) = token {
        let _ = token.send(
            host,
            player,
            &Reply {
                text: text.to_string(),
                action: 1,
                source: source.to_string(),
                origin_x: origin[0],
                origin_y: origin[1],
                origin_z: origin[2],
                layer,
                ..Default::default()
            },
        );
    }
}
