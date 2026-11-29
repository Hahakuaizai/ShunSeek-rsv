//! 使用频次存储（对应 C# 版 UsageStore）：用户每打开一个结果记一次，
//! 搜索排序时给常打开的条目加分。加分规则与 C# 版一致：
//! min(次数, 50) × 0.2 +（7 天内用过 ? 2 : 0）。
//!
//! 与 C# 版的差别只有落盘格式：C# 用 JSON，我们用一个紧凑二进制
//! （"SSKUSG01" + 条数 + [路径长度, 路径字节, 次数, 上次使用 unix 秒]），
//! 加载失败/文件损坏一律当空表，绝不拖垮主流程——这点和 C# 版相同。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy)]
struct Info {
    count: u32,
    last_used_unix: u64,
}

pub struct UsageStore {
    map: HashMap<String, Info>,
    /// 查询词 -> 最近在该查询下打开的小写路径（Query 亲和度记忆）。
    query_prefs: HashMap<String, String>,
    file_path: Option<PathBuf>,
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl UsageStore {
    pub fn load(file_path: Option<PathBuf>) -> UsageStore {
        let mut store = UsageStore {
            map: HashMap::new(),
            query_prefs: HashMap::new(),
            file_path: file_path.clone(),
        };
        if let Some(p) = &file_path {
            if let Ok(data) = std::fs::read(p) {
                store.parse(&data);
            }
        }
        store
    }

    fn parse(&mut self, data: &[u8]) {
        if data.len() < 12 {
            return;
        }
        let magic = &data[0..8];
        if magic != b"SSKUSG01" && magic != b"SSKUSG02" {
            return;
        }
        let count = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let mut cur = 12usize;
        for _ in 0..count {
            if cur + 4 > data.len() {
                return;
            }
            let len = u32::from_le_bytes(data[cur..cur + 4].try_into().unwrap()) as usize;
            cur += 4;
            if cur + len + 12 > data.len() {
                return;
            }
            let path = match std::str::from_utf8(&data[cur..cur + len]) {
                Ok(s) => s.to_string(),
                Err(_) => return,
            };
            cur += len;
            let cnt = u32::from_le_bytes(data[cur..cur + 4].try_into().unwrap());
            let last = u64::from_le_bytes(data[cur + 4..cur + 12].try_into().unwrap());
            cur += 12;
            self.map.insert(
                path.to_lowercase(),
                Info {
                    count: cnt,
                    last_used_unix: last,
                },
            );
        }
        if magic == b"SSKUSG02" && cur + 4 <= data.len() {
            let qcount = u32::from_le_bytes(data[cur..cur + 4].try_into().unwrap()) as usize;
            cur += 4;
            for _ in 0..qcount {
                if cur + 4 > data.len() {
                    return;
                }
                let qlen = u32::from_le_bytes(data[cur..cur + 4].try_into().unwrap()) as usize;
                cur += 4;
                if cur + qlen + 4 > data.len() {
                    return;
                }
                let q = match std::str::from_utf8(&data[cur..cur + qlen]) {
                    Ok(s) => s.to_string(),
                    Err(_) => return,
                };
                cur += qlen;
                let plen = u32::from_le_bytes(data[cur..cur + 4].try_into().unwrap()) as usize;
                cur += 4;
                if cur + plen > data.len() {
                    return;
                }
                let p = match std::str::from_utf8(&data[cur..cur + plen]) {
                    Ok(s) => s.to_string(),
                    Err(_) => return,
                };
                cur += plen;
                self.query_prefs.insert(q, p);
            }
        }
    }

    /// 记录一次打开。落盘由调用方在空闲时调 save（避免每次打开都写盘）。
    pub fn record_use(&mut self, path: &str) {
        let key = path.to_lowercase();
        let info = self.map.entry(key).or_insert(Info {
            count: 0,
            last_used_unix: 0,
        });
        info.count += 1;
        info.last_used_unix = now_unix();
    }

    /// 记录用户在特定查询词下选中的结果路径，供下次同查询跨档提权。
    pub fn record_query_use(&mut self, query: &str, path: &str) {
        let q = query.trim().to_lowercase();
        if q.is_empty() || path.is_empty() {
            return;
        }
        if self.query_prefs.len() >= 1024 && !self.query_prefs.contains_key(&q) {
            if let Some(oldest_k) = self.query_prefs.keys().next().cloned() {
                self.query_prefs.remove(&oldest_k);
            }
        }
        self.query_prefs.insert(q, path.to_lowercase());
    }

    /// 判断路径是否为该查询词的历史首选绑定。
    pub fn is_query_preferred(&self, query: &str, path: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return false;
        }
        self.query_prefs
            .get(&q)
            .map(|p| p.eq_ignore_ascii_case(path))
            .unwrap_or(false)
    }

    /// 排序加分（路径大小写不敏感 + 时间衰减梯度：1h +6、24h +4、7d +2）。
    pub fn boost(&self, path: &str) -> f32 {
        let key = path.to_lowercase();
        match self.map.get(&key) {
            None => 0.0,
            Some(info) => {
                let mut b = (info.count.min(50) as f32) * 0.25;
                let age = now_unix().saturating_sub(info.last_used_unix);
                if age < 3600 {
                    b += 6.0;
                } else if age < 24 * 3600 {
                    b += 4.0;
                } else if age < 7 * 24 * 3600 {
                    b += 2.0;
                }
                b
            }
        }
    }

    /// 首页（常用列表）用：全部已记录条目的快照
    /// (小写路径, 次数, 上次使用 unix 秒)。表本身通常只有几百条，
    /// UI 拿它去索引里反查下标，比逐条 boost() 试探便宜得多。
    pub fn snapshot(&self) -> Vec<(String, u32, u64)> {
        self.map
            .iter()
            .map(|(p, i)| (p.clone(), i.count, i.last_used_unix))
            .collect()
    }

    /// 清空全部使用记录（设置里的「清除使用记录」用）：表清零后由
    /// 调用方 save 落盘，写出的就是空表，常用统计从零开始。
    pub fn clear(&mut self) {
        self.map.clear();
        self.query_prefs.clear();
    }

    pub fn save(&self) -> io::Result<()> {
        let Some(p) = &self.file_path else {
            return Ok(());
        };
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = Vec::with_capacity(16 + self.map.len() * 32 + self.query_prefs.len() * 32);
        out.extend_from_slice(b"SSKUSG02");
        out.extend_from_slice(&(self.map.len() as u32).to_le_bytes());
        for (path, info) in &self.map {
            out.extend_from_slice(&(path.len() as u32).to_le_bytes());
            out.extend_from_slice(path.as_bytes());
            out.extend_from_slice(&info.count.to_le_bytes());
            out.extend_from_slice(&info.last_used_unix.to_le_bytes());
        }
        out.extend_from_slice(&(self.query_prefs.len() as u32).to_le_bytes());
        for (q, path) in &self.query_prefs {
            out.extend_from_slice(&(q.len() as u32).to_le_bytes());
            out.extend_from_slice(q.as_bytes());
            out.extend_from_slice(&(path.len() as u32).to_le_bytes());
            out.extend_from_slice(path.as_bytes());
        }
        std::fs::write(p, out)
    }
}
