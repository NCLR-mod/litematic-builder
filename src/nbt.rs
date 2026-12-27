//! 流式 NBT 读取器：大投影按标签逐个读，不把整个解压结果和长数组树复制进内存。

use std::io::{BufRead, BufReader, Read};

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum Value {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<i8>),
    Str(String),
    List(Vec<Value>),
    Compound(Vec<(String, Value)>),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Compound(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Value::Byte(v) => Some(*v as i32),
            Value::Short(v) => Some(*v as i32),
            Value::Int(v) => Some(*v),
            Value::Long(v) => i32::try_from(*v).ok(),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(items) => Some(items.as_slice()),
            _ => None,
        }
    }
}

pub struct StreamReader<R: Read> {
    inner: BufReader<R>,
}

fn eof() -> String {
    "NBT 数据提前结束".to_string()
}

impl<R: Read> StreamReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            inner: BufReader::with_capacity(64 * 1024, reader),
        }
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let mut buf = [0u8; N];
        self.inner.read_exact(&mut buf).map_err(|_| eof())?;
        Ok(buf)
    }

    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.fixed::<1>()?[0])
    }

    pub fn i16(&mut self) -> Result<i16, String> {
        Ok(i16::from_be_bytes(self.fixed::<2>()?))
    }

    pub fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_be_bytes(self.fixed::<2>()?))
    }

    pub fn i32(&mut self) -> Result<i32, String> {
        Ok(i32::from_be_bytes(self.fixed::<4>()?))
    }

    pub fn i64(&mut self) -> Result<i64, String> {
        Ok(i64::from_be_bytes(self.fixed::<8>()?))
    }

    fn f32(&mut self) -> Result<f32, String> {
        Ok(f32::from_bits(self.i32()? as u32))
    }

    fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_bits(self.i64()? as u64))
    }

    pub fn string(&mut self) -> Result<String, String> {
        let len = self.u16()? as usize;
        let mut bytes = vec![0u8; len];
        self.inner.read_exact(&mut bytes).map_err(|_| eof())?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn skip_bytes(&mut self, mut len: usize) -> Result<(), String> {
        let mut buf = [0u8; 8192];
        while len > 0 {
            let take = len.min(buf.len());
            self.inner.read_exact(&mut buf[..take]).map_err(|_| eof())?;
            len -= take;
        }
        Ok(())
    }

    /// 最多跳过 `max` 字节（走 BufReader 的缓冲，零拷贝），返回实际跳过的字节数。
    pub fn skip_at_most(&mut self, max: usize) -> Result<usize, String> {
        let mut done = 0usize;
        while done < max {
            let buf = self.inner.fill_buf().map_err(|_| eof())?;
            if buf.is_empty() {
                return Err(eof());
            }
            let take = buf.len().min(max - done);
            self.inner.consume(take);
            done += take;
        }
        Ok(done)
    }

    /// 最多再读 `max` 个 i64 进 `out`，返回读到的个数（供增量解析分块推进）。
    pub fn read_longs_some(&mut self, out: &mut Vec<i64>, max: usize) -> Result<usize, String> {
        let mut done = 0usize;
        while done < max {
            let buf = self.inner.fill_buf().map_err(|_| eof())?;
            if buf.is_empty() {
                return Err(eof());
            }
            let ready = buf.len() / 8;
            let take = ready.min(max - done);
            if take == 0 {
                // 缓冲里不足一个 long：先补齐 8 字节再解码
                let mut tail = [0u8; 8];
                self.inner.read_exact(&mut tail).map_err(|_| eof())?;
                out.push(i64::from_be_bytes(tail));
                done += 1;
                continue;
            }
            for chunk in buf[..take * 8].chunks_exact(8) {
                out.push(i64::from_be_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]));
            }
            self.inner.consume(take * 8);
            done += take;
        }
        Ok(done)
    }

    /// 跳过一个标签的负载，不分配大数组。
    pub fn skip_payload(&mut self, tag: u8) -> Result<(), String> {
        match tag {
            1 => {
                self.skip_bytes(1)?;
            }
            2 => {
                self.skip_bytes(2)?;
            }
            3 | 5 => {
                self.skip_bytes(4)?;
            }
            4 | 6 => {
                self.skip_bytes(8)?;
            }
            7 => {
                let len = self.i32()?.max(0) as usize;
                self.skip_bytes(len)?;
            }
            8 => {
                let len = self.u16()? as usize;
                self.skip_bytes(len)?;
            }
            9 => {
                let elem = self.u8()?;
                let len = self.i32()?.max(0) as usize;
                let fixed = match elem {
                    1 => Some(1usize),
                    2 => Some(2),
                    3 | 5 => Some(4),
                    4 | 6 => Some(8),
                    _ => None,
                };
                if let Some(size) = fixed {
                    let bytes = len.checked_mul(size).ok_or_else(|| "NBT 长度溢出".to_string())?;
                    self.skip_bytes(bytes)?;
                } else {
                    if len > 100_000_000 {
                        return Err("NBT 列表长度异常".to_string());
                    }
                    for _ in 0..len {
                        self.skip_payload(elem)?;
                    }
                }
            }
            10 => loop {
                let t = self.u8()?;
                if t == 0 {
                    break;
                }
                let _name = self.string()?;
                self.skip_payload(t)?;
            },
            11 => {
                let len = self.i32()?.max(0) as usize;
                let bytes = len.checked_mul(4).ok_or_else(|| "NBT 长度溢出".to_string())?;
                self.skip_bytes(bytes)?;
            }
            12 => {
                let len = self.i32()?.max(0) as usize;
                let bytes = len.checked_mul(8).ok_or_else(|| "NBT 长度溢出".to_string())?;
                self.skip_bytes(bytes)?;
            }
            other => return Err(format!("未知 NBT 标签：{other}")),
        }
        Ok(())
    }

    /// 读取小块标签值（Position/Size/BlockStatePalette/Metadata）。
    pub fn read_value(&mut self, tag: u8) -> Result<Value, String> {
        match tag {
            1 => Ok(Value::Byte(self.u8()? as i8)),
            2 => Ok(Value::Short(self.i16()?)),
            3 => Ok(Value::Int(self.i32()?)),
            4 => Ok(Value::Long(self.i64()?)),
            5 => Ok(Value::Float(self.f32()?)),
            6 => Ok(Value::Double(self.f64()?)),
            7 => {
                let len = self.i32()?.max(0) as usize;
                if len > 16_000_000 {
                    return Err("NBT ByteArray 过大".to_string());
                }
                let mut bytes = vec![0u8; len];
                self.inner.read_exact(&mut bytes).map_err(|_| eof())?;
                Ok(Value::ByteArray(bytes.into_iter().map(|b| b as i8).collect()))
            }
            8 => Ok(Value::Str(self.string()?)),
            9 => {
                let elem = self.u8()?;
                let len = self.i32()?.max(0) as usize;
                if len > 4_000_000 {
                    return Err("NBT List 过大".to_string());
                }
                let mut items = Vec::with_capacity(len.min(1 << 20));
                for _ in 0..len {
                    items.push(self.read_value(elem)?);
                }
                Ok(Value::List(items))
            }
            10 => {
                let mut items: Vec<(String, Value)> = Vec::new();
                loop {
                    let t = self.u8()?;
                    if t == 0 {
                        break;
                    }
                    let name = self.string()?;
                    let value = self.read_value(t)?;
                    items.push((name, value));
                }
                Ok(Value::Compound(items))
            }
            11 => {
                let len = self.i32()?.max(0) as usize;
                if len > 4_000_000 {
                    return Err("NBT IntArray 过大".to_string());
                }
                let mut items = Vec::with_capacity(len.min(1 << 20));
                for _ in 0..len {
                    items.push(self.i32()?);
                }
                Ok(Value::IntArray(items))
            }
            12 => {
                let len = self.i32()?.max(0) as usize;
                if len > 32_000_000 {
                    return Err("NBT LongArray 过大".to_string());
                }
                let mut items = Vec::with_capacity(len.min(1 << 20));
                for _ in 0..len {
                    items.push(self.i64()?);
                }
                Ok(Value::LongArray(items))
            }
            other => Err(format!("未知 NBT 标签：{other}")),
        }
    }

    /// 读取 LongArray，或元素为 Long 的 List。
    pub fn read_longs(&mut self, tag: u8) -> Result<Vec<i64>, String> {
        match tag {
            12 => {
                let len = self.i32()?.max(0) as usize;
                if len > 32_000_000 {
                    return Err("BlockStates 过大".to_string());
                }
                let mut out = Vec::with_capacity(len);
                for _ in 0..len {
                    out.push(self.i64()?);
                }
                Ok(out)
            }
            9 => {
                let elem = self.u8()?;
                if elem != 4 {
                    return Err("BlockStates 列表元素不是 Long".to_string());
                }
                let len = self.i32()?.max(0) as usize;
                if len > 32_000_000 {
                    return Err("BlockStates 过大".to_string());
                }
                let mut out = Vec::with_capacity(len);
                for _ in 0..len {
                    out.push(self.i64()?);
                }
                Ok(out)
            }
            other => Err(format!("BlockStates 标签类型不支持：{other}")),
        }
    }
}
