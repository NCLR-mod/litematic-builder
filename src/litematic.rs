//! `.litematic` 增量解析：两遍流式读 gzip NBT，按区域汇总成逐层的 x 向连续段。
//!
//! 关键点：一次 [step] 只做有限的工作量（`budget` 单位），所以大投影可以拆到很多个
//! 服务端 tick 里慢慢解析。客户端对单次 hook 调用只给 100 ms 预算，整份大投影一次
//! 解析完必然超时（超时后这次调用被丢弃，投影就“加载不起来”）。
//!
//! 不保存 dense 的 size.x*size.y*size.z 数组，也不把整个 NBT 树常驻内存；
//! 179 个区域、1408×384×1408 的多区域大投影也能按压缩段存进 wasm 内存。

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use crate::nbt::{StreamReader, Value};

/// 0xFFFF 表示空位/空气（全局调色板最多 65534 项）。
pub const EMPTY: u16 = u16::MAX;

/// 一层里沿 X 连续、同方块的段。
#[derive(Clone, Copy, Debug)]
pub struct Run {
    pub x: u16,
    pub z: u16,
    pub len: u16,
    /// 全局调色板下标
    pub block: u16,
}

#[allow(dead_code)]
pub struct Structure {
    /// Inclusive sub-region bounds in normalized local coordinates. None means the bounded index is unavailable.
    pub region_boxes: Option<Vec<([i32;3],[i32;3])>>,
    pub size: [i32; 3],
    /// 全局调色板，元素是方块状态串
    pub palette: Vec<String>,
    /// 长度 = size.y，按 y 分层；空层为空 Vec
    pub layers: Vec<Vec<Run>>,
    pub regions: usize,
    pub blocks: u64,
}

// ── 工作量单位 ────────────────────────────────────────────────────────
// 单位≈原生端 1 纳秒的工作量，按各阶段实测耗时折算：
// 跳读 1 字节约 1、解码 1 格约 2、读 1 个 long（含解析）约 8、
// 整理阶段一条段要排序+合并+重建数组，约 25。

const U_BYTE: i64 = 1;
const U_LONG: i64 = 8;
const U_CELL: i64 = 2;
const U_RUN: i64 = 25;
/// 一层超过这么多段就不排序合并了（单次调用里排这么大一片会撑破宿主预算）
const SORT_CAP: usize = 8_000;

type Reader = StreamReader<Box<dyn Read + Send>>;

/// 共享同一份压缩数据的分段读取器（不复制整份文件）。
struct SharedBytes {
    data: Arc<Vec<u8>>,
    at: usize,
}

impl Read for SharedBytes {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rest = &self.data[self.at.min(self.data.len())..];
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.at += n;
        Ok(n)
    }
}

fn open_reader(bytes: &Arc<Vec<u8>>) -> Result<Reader, String> {
    let shared = SharedBytes {
        data: Arc::clone(bytes),
        at: 0,
    };
    let gz = bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b;
    let reader: Box<dyn Read + Send> = if gz {
        Box::new(flate2::read::MultiGzDecoder::new(shared))
    } else {
        Box::new(shared)
    };
    let mut r = StreamReader::new(reader);
    let tag = r.u8()?;
    if tag != 10 {
        return Err(format!("NBT 根标签不是 Compound（实际 {tag}）"));
    }
    let _root_name = r.string()?;
    Ok(r)
}

fn vec3(value: &Value, what: &str) -> Result<[i32; 3], String> {
    if let Value::IntArray(arr) = value
        && arr.len() >= 3
    {
        return Ok([arr[0], arr[1], arr[2]]);
    }
    let key = |k: &str| value.get(k).and_then(|v| v.as_i32());
    Ok([
        key("x").ok_or_else(|| format!("{what}.x 缺失"))?,
        key("y").ok_or_else(|| format!("{what}.y 缺失"))?,
        key("z").ok_or_else(|| format!("{what}.z 缺失"))?,
    ])
}

fn palette_string(entry: &Value) -> Option<String> {
    let name = entry.get("Name")?.as_str()?.to_string();
    let mut out = name;
    if let Some(Value::Compound(props)) = entry.get("Properties")
        && !props.is_empty()
    {
        let mut pairs: Vec<String> = props
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|val| format!("{k}={val}")))
            .collect();
        pairs.sort();
        out.push('[');
        out.push_str(&pairs.join(","));
        out.push(']');
    }
    Some(out)
}

/// 只把真正的空气/结构空位当空位，不能用 `contains("air")`：
/// `minecraft:stone_brick_stairs` 里也含有 `air`。
fn is_air_or_void(state: &str) -> bool {
    let base = state.split('[').next().unwrap_or(state).trim();
    let base = base.strip_prefix("minecraft:").unwrap_or(base);
    matches!(base, "air" | "cave_air" | "void_air" | "structure_void")
}

fn region_bounds(pos: [i32; 3], raw: [i32; 3]) -> Option<([i32; 3], [i32; 3])> {
    let mut min = [0i32; 3];
    let mut size = [0i32; 3];
    for axis in 0..3 {
        let s = raw[axis];
        size[axis] = s.checked_abs()?;
        min[axis] = if s < 0 { pos[axis].checked_add(s + 1)? } else { pos[axis] };
        min[axis].checked_add(size[axis])?;
    }
    Some((min, size))
}

// ── 增量解析器 ────────────────────────────────────────────────────────

#[derive(Default)]
struct RegionScratch {
    pos: Option<[i32; 3]>,
    raw_size: Option<[i32; 3]>,
    palette: Option<Vec<String>>,
    longs: Option<Vec<i64>>,
}

/// 跳跃一段无关负载的状态（显式栈，可随时暂停）。
enum Skip {
    Compound,
    List { elem: u8, remaining: usize },
    Bytes { remaining: usize },
}

struct LongJob {
    total: usize,
    next: usize,
}

/// 单个区域解码到一半的游标，可跨 tick 继续。
struct Decode {
    /// 区域尺寸
    size: [usize; 3],
    /// 区域左上角相对整个投影原点的偏移
    off: [i32; 3],
    mapped: Vec<u16>,
    bits: u32,
    mask: u128,
    longs: Vec<i64>,
    ly: usize,
    lz: usize,
    lx: usize,
    acc: u128,
    have: u32,
    long_idx: usize,
    run_start: i32,
    run_len: u16,
    run_block: u16,
    /// 最多收多少段（预览用；服务端不设上限）
    cap: usize,
    added: usize,
    /// 因为超上限被丢掉的段数
    dropped: u64,
}

impl Decode {
    fn push_run(&mut self, layers: &mut [Vec<Run>]) {
        if self.run_len == 0 {
            return;
        }
        if self.added >= self.cap {
            self.dropped += 1;
            self.run_len = 0;
            return;
        }
        self.added += 1;
        let y = self.off[1] + self.ly as i32;
        if y >= 0
            && let Some(layer) = layers.get_mut(y as usize)
        {
            layer.push(Run {
                x: self.run_start as u16,
                z: (self.off[2] + self.lz as i32) as u16,
                len: self.run_len,
                block: self.run_block,
            });
        }
        self.run_len = 0;
    }

    /// 推进最多 `budget` 单位；返回 true 表示这个区域解码完了。
    fn step(&mut self, budget: &mut i64, layers: &mut [Vec<Run>], work: &mut [u64; 4]) -> bool {
        while *budget > 0 {
            if self.ly >= self.size[1] {
                return true;
            }
            if self.lx >= self.size[0] {
                self.push_run(layers);
                self.lx = 0;
                self.lz += 1;
                if self.lz >= self.size[2] {
                    self.lz = 0;
                    self.ly += 1;
                }
                continue;
            }
            while self.have < self.bits {
                if self.long_idx < self.longs.len() {
                    self.acc |= (self.longs[self.long_idx] as u64 as u128) << self.have;
                    self.long_idx += 1;
                }
                self.have += 64;
            }
            let entry = (self.acc & self.mask) as usize;
            self.acc >>= self.bits;
            self.have -= self.bits;

            let px = self.off[0] + self.lx as i32;
            let block = self.mapped.get(entry).copied().unwrap_or(EMPTY);
            if block == EMPTY {
                self.push_run(layers);
            } else if self.run_len > 0
                && block == self.run_block
                && self.run_len < u16::MAX
                && self.run_start + i32::from(self.run_len) == px
            {
                self.run_len += 1;
            } else {
                self.push_run(layers);
                self.run_start = px;
                self.run_len = 1;
                self.run_block = block;
            }
            self.lx += 1;
            *budget -= U_CELL;
            work[2] += 1;
        }
        false
    }
}

pub struct Parser {
    src: Arc<Vec<u8>>,
    reader: Option<Reader>,
    reader_live: bool,
    restart: bool,
    /// 0 = 量边界，1 = 解码区域，2 = 整理分层，3 = 完成
    pass: u8,
    /// 0 = 根复合，1 = Regions 复合，2 = 单个区域复合
    level: u8,
    skip: Vec<Skip>,
    longs: Option<LongJob>,
    decode: Option<Decode>,
    scratch: RegionScratch,
    min_all: [i32; 3],
    max_all: [i32; 3],
    regions: usize,
    region_boxes: Option<Vec<([i32;3],[i32;3])>>,
    regions_done: usize,
    saw_regions: bool,
    size: [i32; 3],
    layers: Vec<Vec<Run>>,
    palette: Vec<String>,
    palette_map: HashMap<String, u16>,
    finish_y: usize,
    blocks: u64,
    structure: Option<Structure>,
    /// 调试用工作量累计：(跳读字节, long 个数, 解码格数, 整理段数)
    pub work: [u64; 4],
    /// 最多保留多少段（默认不限）。客户端预览用它防止大投影撑爆内存。
    pub run_cap: usize,
    /// 因超上限被丢掉的段数
    pub runs_dropped: u64,
}

impl Parser {
    pub fn new(bytes: Arc<Vec<u8>>) -> Result<Self, String> {
        let mut parser = Parser {
            src: bytes,
            reader: None,
            reader_live: false,
            restart: true,
            pass: 0,
            level: 0,
            skip: Vec::new(),
            longs: None,
            decode: None,
            scratch: RegionScratch::default(),
            min_all: [i32::MAX; 3],
            max_all: [i32::MIN; 3],
            regions: 0,
            region_boxes: Some(Vec::new()),
            regions_done: 0,
            saw_regions: false,
            size: [0; 3],
            layers: Vec::new(),
            palette: Vec::new(),
            palette_map: HashMap::new(),
            finish_y: 0,
            blocks: 0,
            structure: None,
            work: [0; 4],
            run_cap: usize::MAX,
            runs_dropped: 0,
        };
        // 先做一个最小检查：文件能打开、根标签对
        parser.reader = Some(open_reader(&parser.src)?);
        parser.reader_live = true;
        parser.restart = false;
        Ok(parser)
    }

    /// 推进最多 `budget` 单位的工作量；返回 true 表示解析完成。
    /// 预算用完后可以下一 tick 继续调用，状态全部保存在这里。
    pub fn step(&mut self, budget: &mut i64) -> Result<bool, String> {
        while *budget > 0 && self.structure.is_none() {
            if self.reader.is_none() && !self.restart {
                // 数据已经读完，只剩整理分层
                self.step_finalize(budget)?;
                continue;
            }
            if self.restart {
                self.restart = false;
                self.reader = Some(open_reader(&self.src)?);
                self.reader_live = true;
                self.level = 0;
                self.skip.clear();
            }
            let Some(mut reader) = self.reader.take() else {
                return Err("解析器状态异常".to_string());
            };
            let outcome = self.advance(&mut reader, budget);
            if self.reader_live {
                self.reader = Some(reader);
            }
            outcome?;
        }
        Ok(self.structure.is_some())
    }

    pub fn take(&mut self) -> Option<Structure> {
        self.structure.take()
    }

    /// 进度文字，给玩家看的
    pub fn progress(&self) -> String {
        match self.pass {
            0 => "读取结构".to_string(),
            1 => {
                if self.regions == 0 {
                    "解码方块".to_string()
                } else {
                    format!("解码方块 {}/{} 区域", self.regions_done, self.regions)
                }
            }
            2 => format!("整理分层 {}/{}", self.finish_y, self.size[1].max(0)),
            _ => "完成".to_string(),
        }
    }

    fn skip_step(&mut self, r: &mut Reader, budget: &mut i64) -> Result<(), String> {
        while *budget > 0 {
            let Some(frame) = self.skip.last_mut() else {
                return Ok(());
            };
            match frame {
                Skip::Bytes { remaining } => {
                    if *remaining == 0 {
                        self.skip.pop();
                        continue;
                    }
                    let cap = (*budget).clamp(1, 1 << 20) as usize;
                    let want = (*remaining).min(cap);
                    let done = r.skip_at_most(want)?;
                    self.work[0] += done as u64;
                    *remaining -= done;
                    *budget -= done as i64 * U_BYTE;
                    if *remaining == 0 {
                        self.skip.pop();
                        continue;
                    }
                    return Ok(());
                }
                Skip::Compound => {
                    let t = r.u8()?;
                    *budget -= U_BYTE;
                    if t == 0 {
                        self.skip.pop();
                        continue;
                    }
                    // 跳过字段名就够了：这里不建字符串（小记录很多时会白花几十毫秒）
                    let mut name_len = r.u16()? as usize;
                    while name_len > 0 {
                        let n = r.skip_at_most(name_len.min(8192))?;
                        name_len -= n;
                        *budget -= n as i64 * U_BYTE;
                    }
                    self.push_skip(r, t)?;
                }
                Skip::List { elem, remaining } => {
                    if *remaining == 0 {
                        self.skip.pop();
                        continue;
                    }
                    *remaining -= 1;
                    let elem = *elem;
                    self.push_skip(r, elem)?;
                }
            }
        }
        Ok(())
    }

    fn push_skip(&mut self, r: &mut Reader, tag: u8) -> Result<(), String> {
        match tag {
            1 => self.skip.push(Skip::Bytes { remaining: 1 }),
            2 => self.skip.push(Skip::Bytes { remaining: 2 }),
            3 | 5 => self.skip.push(Skip::Bytes { remaining: 4 }),
            4 | 6 => self.skip.push(Skip::Bytes { remaining: 8 }),
            7 => {
                let len = r.i32()?.max(0) as usize;
                self.skip.push(Skip::Bytes { remaining: len });
            }
            8 => {
                let len = r.u16()? as usize;
                self.skip.push(Skip::Bytes { remaining: len });
            }
            9 => {
                let elem = r.u8()?;
                let len = r.i32()?.max(0) as usize;
                if len > 100_000_000 {
                    return Err("NBT 列表长度异常".to_string());
                }
                if len == 0 {
                    return Ok(());
                }
                let fixed = match elem {
                    1 => Some(1usize),
                    2 => Some(2),
                    3 | 5 => Some(4),
                    4 | 6 => Some(8),
                    _ => None,
                };
                if let Some(size) = fixed {
                    let bytes = len.checked_mul(size).ok_or_else(|| "NBT 长度溢出".to_string())?;
                    self.skip.push(Skip::Bytes { remaining: bytes });
                } else if matches!(elem, 7 | 8 | 9 | 10 | 11 | 12) {
                    self.skip.push(Skip::List {
                        elem,
                        remaining: len,
                    });
                } else {
                    return Err(format!("未知 NBT 列表元素：{elem}"));
                }
            }
            10 => self.skip.push(Skip::Compound),
            11 => {
                let len = r.i32()?.max(0) as usize;
                let bytes = len.checked_mul(4).ok_or_else(|| "NBT 长度溢出".to_string())?;
                self.skip.push(Skip::Bytes { remaining: bytes });
            }
            12 => {
                let len = r.i32()?.max(0) as usize;
                let bytes = len.checked_mul(8).ok_or_else(|| "NBT 长度溢出".to_string())?;
                self.skip.push(Skip::Bytes { remaining: bytes });
            }
            other => return Err(format!("未知 NBT 标签：{other}")),
        }
        Ok(())
    }

    fn advance(&mut self, r: &mut Reader, budget: &mut i64) -> Result<(), String> {
        // 每次推进都记一次固定开销：某些分支（空列表元素）不读字节也不扣预算，
        // 没有这一行的话几十万个元素的列表能在一次调用里转满 100 ms。
        *budget -= 1;
        if !self.skip.is_empty() {
            return self.skip_step(r, budget);
        }
        if let Some(mut job) = self.longs.take() {
            let room = job.total.saturating_sub(job.next);
            let cap = ((*budget / U_LONG).max(1) as usize).min(room);
            let target = self
                .scratch
                .longs
                .as_mut()
                .ok_or_else(|| "BlockStates 缺少缓冲".to_string())?;
            let n = r.read_longs_some(target, cap)?;
            self.work[1] += n as u64;
            job.next += n;
            *budget -= (n as i64) * U_LONG;
            if job.next < job.total {
                self.longs = Some(job);
            }
            return Ok(());
        }
        if let Some(mut decode) = self.decode.take() {
            let mut work = self.work;
            let done = decode.step(budget, &mut self.layers, &mut work);
            self.work = work;
            if done {
                self.runs_dropped += decode.dropped;
            } else {
                self.decode = Some(decode);
            }
            return Ok(());
        }
        match self.pass {
            0 => self.step_bounds(r, budget),
            1 => self.step_regions(r, budget),
            2 => self.step_finalize(budget),
            _ => Ok(()),
        }
    }

    /// 第一遍：只读每个区域的 Position/Size，得到整体边界与区域数。
    fn step_bounds(&mut self, r: &mut Reader, budget: &mut i64) -> Result<(), String> {
        match self.level {
            0 => {
                let tag = r.u8()?;
                *budget -= U_BYTE;
                if tag == 0 {
                    self.begin_regions()?;
                    return Ok(());
                }
                let name = r.string()?;
                if name == "Regions" && tag == 10 {
                    self.saw_regions = true;
                    self.level = 1;
                } else {
                    self.push_skip(r, tag)?;
                }
            }
            1 => {
                let rt = r.u8()?;
                *budget -= U_BYTE;
                if rt == 0 {
                    self.level = 0;
                    return Ok(());
                }
                let _name = r.string()?;
                if rt == 10 {
                    self.scratch = RegionScratch::default();
                    self.level = 2;
                } else {
                    self.push_skip(r, rt)?;
                }
            }
            _ => {
                let ft = r.u8()?;
                *budget -= U_BYTE;
                if ft == 0 {
                    let pos = self
                        .scratch
                        .pos
                        .ok_or_else(|| "区域缺少 Position".to_string())?;
                    let raw = self
                        .scratch
                        .raw_size
                        .ok_or_else(|| "区域缺少 Size".to_string())?;
                    let (min, size) = region_bounds(pos, raw).ok_or("区域坐标溢出")?;
                    if size.iter().all(|&v|v>0){
                        if let Some(boxes)=self.region_boxes.as_mut(){
                            if boxes.len()<4096{boxes.push((min,std::array::from_fn(|a|min[a]+size[a]-1)));}
                            else{self.region_boxes=None;}
                        }
                    }
                    for axis in 0..3 {
                        self.min_all[axis] = self.min_all[axis].min(min[axis]);
                        self.max_all[axis] = self.max_all[axis].max(min[axis] + size[axis]);
                    }
                    self.regions += 1;
                    self.scratch = RegionScratch::default();
                    self.level = 1;
                    return Ok(());
                }
                let fname = r.string()?;
                match fname.as_str() {
                    "Position" if ft == 10 => {
                        let v = r.read_value(ft)?;
                        self.scratch.pos = Some(vec3(&v, "Position")?);
                    }
                    "Size" if ft == 10 => {
                        let v = r.read_value(ft)?;
                        self.scratch.raw_size = Some(vec3(&v, "Size")?);
                    }
                    _ => self.push_skip(r, ft)?,
                }
            }
        }
        Ok(())
    }

    /// 第二遍：解码每个区域。
    fn step_regions(&mut self, r: &mut Reader, budget: &mut i64) -> Result<(), String> {
        match self.level {
            0 => {
                let tag = r.u8()?;
                *budget -= U_BYTE;
                if tag == 0 {
                    self.pass = 2;
                    self.reader_live = false;
                    return Ok(());
                }
                let name = r.string()?;
                if name == "Regions" && tag == 10 {
                    self.level = 1;
                } else {
                    self.push_skip(r, tag)?;
                }
            }
            1 => {
                let rt = r.u8()?;
                *budget -= U_BYTE;
                if rt == 0 {
                    self.level = 0;
                    return Ok(());
                }
                let _name = r.string()?;
                if rt == 10 {
                    self.scratch = RegionScratch::default();
                    self.level = 2;
                } else {
                    self.push_skip(r, rt)?;
                }
            }
            _ => {
                let ft = r.u8()?;
                *budget -= U_BYTE;
                if ft == 0 {
                    self.begin_decode()?;
                    self.regions_done += 1;
                    self.scratch = RegionScratch::default();
                    self.level = 1;
                    return Ok(());
                }
                let fname = r.string()?;
                match fname.as_str() {
                    "Position" if ft == 10 => {
                        let v = r.read_value(ft)?;
                        self.scratch.pos = Some(vec3(&v, "Position")?);
                    }
                    "Size" if ft == 10 => {
                        let v = r.read_value(ft)?;
                        self.scratch.raw_size = Some(vec3(&v, "Size")?);
                    }
                    "BlockStatePalette" if ft == 9 => {
                        let v = r.read_value(ft)?;
                        let list = v.as_list().unwrap_or(&[]);
                        if list.len() > usize::from(EMPTY) {
                            return Err("区域调色板超过 65534 项".to_string());
                        }
                        let mut strings = Vec::with_capacity(list.len());
                        for entry in list {
                            strings.push(
                                palette_string(entry)
                                    .unwrap_or_else(|| "minecraft:air".to_string()),
                            );
                        }
                        self.scratch.palette = Some(strings);
                    }
                    "BlockStates" if ft == 12 || ft == 9 => {
                        let len = if ft == 12 {
                            r.i32()?.max(0) as usize
                        } else {
                            let elem = r.u8()?;
                            if elem != 4 {
                                return Err("BlockStates 列表元素不是 Long".to_string());
                            }
                            r.i32()?.max(0) as usize
                        };
                        if len > 4_000_000 {
                            return Err("BlockStates 过大".to_string());
                        }
                        self.scratch.longs = Some(Vec::with_capacity(len));
                        self.longs = Some(LongJob { total: len, next: 0 });
                        if len == 0 {
                            self.longs = None;
                        }
                    }
                    _ => self.push_skip(r, ft)?,
                }
            }
        }
        Ok(())
    }

    fn begin_regions(&mut self) -> Result<(), String> {
        if !self.saw_regions {
            return Err("不是 litematic：缺少 Regions".to_string());
        }
        if self.regions == 0 {
            return Err("投影里没有任何区域".to_string());
        }
        let size = [
            self.max_all[0].checked_sub(self.min_all[0]).ok_or("投影坐标跨度溢出")?,
            self.max_all[1].checked_sub(self.min_all[1]).ok_or("投影坐标跨度溢出")?,
            self.max_all[2].checked_sub(self.min_all[2]).ok_or("投影坐标跨度溢出")?,
        ];
        if size.iter().any(|s| *s <= 0) {
            return Err("投影尺寸为 0".to_string());
        }
        if size.iter().any(|&v|v>i32::from(u16::MAX)) {
            return Err(format!(
                "投影尺寸过大（{}×{}×{}），单轴上限 65535 格",
                size[0], size[1], size[2]
            ));
        }
        if let Some(boxes)=self.region_boxes.as_mut(){
            for (lo,hi) in boxes.iter_mut(){for a in 0..3{lo[a]-=self.min_all[a];hi[a]-=self.min_all[a];}}
        }
        self.size = size;
        self.layers = vec![Vec::new(); size[1] as usize];
        self.pass = 1;
        self.restart = true;
        self.reader_live = false;
        Ok(())
    }

    fn begin_decode(&mut self) -> Result<(), String> {
        let (Some(pos), Some(raw)) = (self.scratch.pos, self.scratch.raw_size) else {
            return Ok(());
        };
        let local_palette = self.scratch.palette.take().unwrap_or_default();
        let longs = self.scratch.longs.take().unwrap_or_default();
        let (rmin, rsize) = region_bounds(pos, raw).ok_or("区域坐标溢出")?;
        if rsize.iter().any(|s| *s <= 0) || local_palette.is_empty() || longs.is_empty() {
            return Ok(());
        }

        let mut mapped: Vec<u16> = Vec::with_capacity(local_palette.len());
        for state in &local_palette {
            if is_air_or_void(state) {
                mapped.push(EMPTY);
                continue;
            }
            let id = if let Some(id) = self.palette_map.get(state) {
                *id
            } else {
                if self.palette.len() >= usize::from(EMPTY) {
                    return Err("投影调色板超过 65534 种方块状态".to_string());
                }
                let id = self.palette.len() as u16;
                self.palette.push(state.clone());
                self.palette_map.insert(state.clone(), id);
                id
            };
            mapped.push(id);
        }

        let palette_len = local_palette.len().max(1);
        let mut bits = 2usize;
        while (1usize << bits) < palette_len {
            bits += 1;
        }
        if bits > 16 {
            return Err("区域调色板位数异常".to_string());
        }
        self.decode = Some(Decode {
            size: [rsize[0] as usize, rsize[1] as usize, rsize[2] as usize],
            off: [
                rmin[0] - self.min_all[0],
                rmin[1] - self.min_all[1],
                rmin[2] - self.min_all[2],
            ],
            mapped,
            bits: bits as u32,
            mask: (1u128 << bits) - 1,
            longs,
            ly: 0,
            lz: 0,
            lx: 0,
            acc: 0,
            have: 0,
            long_idx: 0,
            run_start: 0,
            run_len: 0,
            run_block: EMPTY,
            cap: self.run_cap,
            added: 0,
            dropped: 0,
        });
        Ok(())
    }

    /// 第三遍：各区域顺序不定，按层内 (z, x) 排序并合并相邻同方块段。
    fn step_finalize(&mut self, budget: &mut i64) -> Result<(), String> {
        while *budget > 0 && self.finish_y < self.layers.len() {
            let y = self.finish_y;
            self.finish_y += 1;
            let layer = &mut self.layers[y];
            if layer.is_empty() {
                continue;
            }
            *budget -= layer.len() as i64 * U_RUN;
            self.work[3] += layer.len() as u64;
            if layer.len() > SORT_CAP {
                // 段太多：排序+合并本身就能跑满一次调用的预算，跳过它
                // （服务端也不依赖它：段本来就不重叠，只是没合并而已）
                for run in &*layer {
                    self.blocks += u64::from(run.len);
                }
                continue;
            }
            layer.sort_unstable_by_key(|run| (run.z, run.x));
            let mut out: Vec<Run> = Vec::with_capacity(layer.len());
            for run in layer.drain(..) {
                if let Some(last) = out.last_mut()
                    && last.z == run.z
                    && last.block == run.block
                    && u32::from(last.x) + u32::from(last.len) == u32::from(run.x)
                {
                    last.len = last.len.saturating_add(run.len);
                } else {
                    out.push(run);
                }
            }
            for run in &out {
                self.blocks += u64::from(run.len);
            }
            *layer = out;
        }
        if self.finish_y >= self.layers.len() {
            self.pass = 3;
            self.structure = Some(Structure {
                size: self.size,
                palette: std::mem::take(&mut self.palette),
                layers: std::mem::take(&mut self.layers),
                regions: self.regions,
                region_boxes: self.region_boxes.take(),
                blocks: self.blocks,
            });
            self.palette_map.clear();
        }
        Ok(())
    }
}

/// 一次跑完（测试与小文件用）。

// ── 旋转 / 镜像 ────────────────────────────────────────────────────────
/// 把方向名（north/east/south/west）转成向量。
fn dir_vec(name: &str) -> Option<(i32, i32)> {
    match name {
        "north" => Some((0, -1)),
        "east" => Some((1, 0)),
        "south" => Some((0, 1)),
        "west" => Some((-1, 0)),
        _ => None,
    }
}
fn vec_dir(dx: i32, dz: i32) -> Option<&'static str> {
    match (dx, dz) {
        (0, -1) => Some("north"),
        (1, 0) => Some("east"),
        (0, 1) => Some("south"),
        (-1, 0) => Some("west"),
        _ => None,
    }
}
/// 镜像（沿 X 轴翻转）后顺时针旋转 rot 个 90°，作用于水平方向向量。
fn xform_vec(dx: i32, dz: i32, rot: u8, mirror: bool) -> (i32, i32) {
    let (mut x, mut z) = if mirror { (-dx, dz) } else { (dx, dz) };
    for _ in 0..(rot & 3) {
        let nx = -z;
        let nz = x;
        x = nx;
        z = nz;
    }
    (x, z)
}
fn xform_angle(r: i32, rot: u8, mirror: bool) -> i32 {
    let mut a = if mirror { -r } else { r };
    a = (a + 4 * (rot & 3) as i32).rem_euclid(16);
    a
}
/// 变换单个方块状态串里的朝向类属性（facing/axis/hinge/shape/rotation/orientation）。
fn transform_rail_shape(val:&str,rot:u8,mirror:bool)->String{
    let dir=|v:&str|dir_vec(v).and_then(|(x,z)|{let (x,z)=xform_vec(x,z,rot,mirror);vec_dir(x,z)});
    if let Some(up)=val.strip_prefix("ascending_"){return dir(up).map(|d|format!("ascending_{d}")).unwrap_or_else(||val.into())}
    let Some((a,b))=val.split_once('_')else{return val.into()};
    let (Some(a),Some(b))=(dir(a),dir(b))else{return val.into()};
    match (a,b){
        ("north","south")|("south","north")=>"north_south",
        ("east","west")|("west","east")=>"east_west",
        ("south","east")|("east","south")=>"south_east",
        ("south","west")|("west","south")=>"south_west",
        ("north","west")|("west","north")=>"north_west",
        ("north","east")|("east","north")=>"north_east",_=>val
    }.into()
}
pub fn transform_state(state: &str, rot: u8, mirror: bool) -> String {
    if rot & 3 == 0 && !mirror {
        return state.to_string();
    }
    let Some(open) = state.find('[') else { return state.to_string() };
    let Some(close) = state.rfind(']') else { return state.to_string() };
    let head = &state[..open];
    let body = &state[open + 1..close];
    let mut out: Vec<String> = Vec::new();
    for part in body.split(',') {
        let Some((k, v)) = part.split_once('=') else { out.push(part.to_string()); continue; };
        let key = k.trim();
        let val = v.trim();
        let new_val: String = match key {
            "facing" => dir_vec(val)
                .and_then(|(dx, dz)| { let (nx, nz) = xform_vec(dx, dz, rot, mirror); vec_dir(nx, nz) })
                .map(|s| s.to_string()).unwrap_or_else(|| val.to_string()),
            "axis" if val == "x" || val == "z" => {
                let (dx, dz) = if val == "x" { (1, 0) } else { (0, 1) };
                let (nx, nz) = xform_vec(dx, dz, rot, mirror);
                if nx != 0 { "x".to_string() } else { "z".to_string() }
            }
            "hinge" if mirror => if val == "left" { "right".to_string() } else if val == "right" { "left".to_string() } else { val.to_string() },
            "shape" if matches!(head,"minecraft:rail"|"minecraft:powered_rail"|"minecraft:detector_rail"|"minecraft:activator_rail") => transform_rail_shape(val,rot,mirror),
            "shape" if mirror => match val {
                "inner_left" => "inner_right".to_string(),
                "inner_right" => "inner_left".to_string(),
                "outer_left" => "outer_right".to_string(),
                "outer_right" => "outer_left".to_string(),
                _ => val.to_string(),
            },
            "rotation" | "orientation" | "facing_direction" => {
                if key == "rotation" {
                    if let Ok(r) = val.parse::<i32>() { xform_angle(r, rot, mirror).to_string() } else { val.to_string() }
                } else { val.to_string() }
            }
            _ => val.to_string(),
        };
        let key=if head=="minecraft:redstone_wire"{dir_vec(key).and_then(|(x,z)|{let (x,z)=xform_vec(x,z,rot,mirror);vec_dir(x,z)}).unwrap_or(key)}else{key};
        out.push(format!("{key}={new_val}"));
    }
    format!("{head}[{}]", out.join(","))
}

/// 对整份投影做镜像 + 旋转（先镜像再顺时针旋转 rot*90°）。方块状态朝向同步变换。
/// 奇数旋转会把原 X 向连续段拆成单格段（几何上变为 Z 向），属预期代价。
fn transform_xz(x:i32,z:i32,w:i32,d:i32,rot:u8,mirror:bool)->(i32,i32){
    let mx=if mirror{w-1-x}else{x};
    match rot&3{1=>(d-1-z,mx),2=>(w-1-mx,d-1-z),3=>(z,w-1-mx),_=>(mx,z)}
}
pub fn transform(mut s: Structure, rot: u8, mirror: bool) -> Structure {
    let rot = rot & 3;
    if rot == 0 && !mirror {
        return s;
    }
    for text in s.palette.iter_mut() {
        *text = transform_state(text, rot, mirror);
    }
    let w = s.size[0].max(1);
    let d = s.size[2].max(1);
    let new_size = if rot & 1 == 1 { [s.size[2], s.size[1], s.size[0]] } else { s.size };
    let nw = new_size[0].max(1) as usize;
    let nd = new_size[2].max(1) as usize;
    if let Some(boxes)=s.region_boxes.as_mut(){
        for (lo,hi) in boxes{
            let a=transform_xz(lo[0],lo[2],w,d,rot,mirror);
            let b=transform_xz(hi[0],hi[2],w,d,rot,mirror);
            lo[0]=a.0.min(b.0);lo[2]=a.1.min(b.1);hi[0]=a.0.max(b.0);hi[2]=a.1.max(b.1);
        }
    }
    let old_layers = std::mem::take(&mut s.layers);
    let mut layers: Vec<Vec<Run>> = Vec::with_capacity(old_layers.len());
    for layer in old_layers {
        let mut rows: Vec<Vec<Run>> = vec![Vec::new(); nd];
        for run in layer {
            let len = run.len as i32;
            for j in 0..len {
                let ox = run.x as i32 + j;
                let oz = run.z as i32;
                let (nx,nz)=transform_xz(ox,oz,w,d,rot,mirror);
                if nx < 0 || nx >= nw as i32 || nz < 0 || nz >= nd as i32 { continue; }
                rows[nz as usize].push(Run { x: nx as u16, z: nz as u16, len: 1, block: run.block });
            }
        }
        let mut out: Vec<Run> = Vec::new();
        for mut row in rows {
            if row.is_empty() { continue; }
            if row.len() > 1 { row.sort_unstable_by_key(|r| r.x); }
            let mut start = 0usize;
            while start < row.len() {
                let mut end = start + 1;
                while end < row.len()
                    && row[end].block == row[start].block
                    && row[end].x as u32 == row[end - 1].x as u32 + 1
                    && row[end].z == row[start].z
                {
                    end += 1;
                }
                out.push(Run {
                    x: row[start].x,
                    z: row[start].z,
                    len: (end - start) as u16,
                    block: row[start].block,
                });
                start = end;
            }
        }
        layers.push(out);
    }
    s.layers = layers;
    s.size = new_size;
    s
}

pub fn parse_shared(bytes: Arc<Vec<u8>>) -> Result<Structure, String> {
    let mut parser = Parser::new(bytes)?;
    let mut budget = i64::MAX;
    loop {
        if parser.step(&mut budget)? {
            break;
        }
        if budget <= 0 {
            return Err("解析预算意外耗尽".to_string());
        }
    }
    parser.take().ok_or_else(|| "解析没有结果".to_string())
}

pub fn parse(bytes: &[u8]) -> Result<Structure, String> {
    parse_shared(Arc::new(bytes.to_vec()))
}

#[cfg(test)]
#[test]
fn rectangular_rotation_keeps_far_cells_and_each_region_bounds(){
    for rot in 0..4{for mirror in [false,true]{
        let input=Structure{size:[8,1,3],palette:vec!["minecraft:stone".into()],
            layers:vec![vec![Run{x:6,z:2,len:2,block:0},Run{x:0,z:0,len:1,block:0}]],
            regions:2,region_boxes:Some(vec![([0,0,0],[0,0,0]),([6,0,2],[7,0,2])]),blocks:3};
        let out=transform(input,rot,mirror);
        let cells:std::collections::BTreeSet<_>=out.layers[0].iter().flat_map(|r|(r.x..r.x+r.len).map(move |x|[i32::from(x),0,i32::from(r.z)])).collect();
        assert_eq!(cells.len(),3);
        let boxes=out.region_boxes.unwrap();
        assert_eq!(boxes.len(),2);
        for (lo,hi) in boxes{assert!((0..3).all(|a|lo[a]>=0&&hi[a]<out.size[a]&&lo[a]<=hi[a]));for x in lo[0]..=hi[0]{for z in lo[2]..=hi[2]{assert!(cells.contains(&[x,0,z]));}}}
    }}
    assert_eq!(region_bounds([10,4,12],[-3,2,1]),Some(([8,4,12],[3,2,1])));
    assert!(region_bounds([0,0,0],[i32::MIN,1,1]).is_none());
    assert!(region_bounds([i32::MAX,0,0],[1,1,1]).is_none());
}

#[test]fn rotating_and_mirroring_rails_preserves_connections(){
 assert_eq!(transform_state("minecraft:rail[shape=north_south]",1,false),"minecraft:rail[shape=east_west]");
 assert_eq!(transform_state("minecraft:powered_rail[powered=true,shape=ascending_north]",1,false),"minecraft:powered_rail[powered=true,shape=ascending_east]");
 assert_eq!(transform_state("minecraft:rail[shape=south_east]",0,true),"minecraft:rail[shape=south_west]");
 assert_eq!(transform_state("minecraft:rail[shape=north_west]",1,false),"minecraft:rail[shape=north_east]");
 for shape in ["north_south","east_west","ascending_north","ascending_east","ascending_south","ascending_west","south_east","south_west","north_east","north_west"]{let state=format!("minecraft:rail[shape={shape}]");let mut rotated=state.clone();for _ in 0..4{rotated=transform_state(&rotated,1,false);}assert_eq!(state,rotated);assert_eq!(state,transform_state(&transform_state(&state,0,true),0,true));}
}

#[test]fn wire_connections_rotate_and_mirror_with_schematic(){
 let a="minecraft:redstone_wire[north=up,east=side,south=none,west=none,power=9]";
 assert_eq!(transform_state(a,1,false),"minecraft:redstone_wire[east=up,south=side,west=none,north=none,power=9]");
 assert_eq!(transform_state(a,0,true),"minecraft:redstone_wire[north=up,west=side,south=none,east=none,power=9]");
}
