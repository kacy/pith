// Rust (tokio) counterpart to bench/kv_server.pith and bench/kv_server.go:
// pipelined RESP2 sharded in-memory KV cache with identical 64-shard FNV-1a
// routing and O(1) index-slab LRU eviction.
//
// Worker threads come from TOKIO_WORKERS (default: tokio default).
// Usage:
//   TOKIO_WORKERS=16 kv_server_rust [port] [max_keys]
use std::collections::HashMap;
use std::env;
use std::io::Write;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const NUM_SHARDS: usize = 64;
const DEFAULT_PORT: u16 = 18379;
const DEFAULT_MAX_KEYS: usize = 65536;
const READ_CHUNK: usize = 16384;
const MAX_BULK_LEN: usize = 1048576;

#[inline]
fn shard_index(key: &[u8]) -> usize {
    let mut h: u32 = 2166136261;
    for &b in key {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    (h as usize) & (NUM_SHARDS - 1)
}

fn parse_i64_strict(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.is_empty() {
        return None;
    }
    let (neg, start) = if b[0] == b'-' {
        if b.len() == 1 {
            return None;
        }
        (true, 1)
    } else {
        (false, 0)
    };
    let mut acc: i64 = 0;
    for &c in &b[start..] {
        if !c.is_ascii_digit() {
            return None;
        }
        let d = (c - b'0') as i64;
        if acc < -922337203685477580 {
            return None;
        }
        if acc == -922337203685477580 {
            if neg {
                if d > 8 {
                    return None;
                }
            } else if d > 7 {
                return None;
            }
        }
        acc = acc * 10 - d;
    }
    if neg {
        Some(acc)
    } else {
        Some(-acc)
    }
}

struct Entry {
    key: String,
    val: String,
    prev: i32,
    next: i32,
}

struct Shard {
    cap: usize,
    index: HashMap<String, usize>,
    entries: Vec<Entry>,
    free: Vec<usize>,
    head: i32,
    tail: i32,
    size: usize,
}

impl Shard {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            index: HashMap::new(),
            entries: Vec::new(),
            free: Vec::new(),
            head: -1,
            tail: -1,
            size: 0,
        }
    }

    #[inline]
    fn unlink(&mut self, slot: usize) {
        let p = self.entries[slot].prev;
        let nx = self.entries[slot].next;
        if p >= 0 {
            self.entries[p as usize].next = nx;
        } else {
            self.head = nx;
        }
        if nx >= 0 {
            self.entries[nx as usize].prev = p;
        } else {
            self.tail = p;
        }
        self.entries[slot].prev = -1;
        self.entries[slot].next = -1;
    }

    #[inline]
    fn link_front(&mut self, slot: usize) {
        let slot_i = slot as i32;
        self.entries[slot].prev = -1;
        self.entries[slot].next = self.head;
        if self.head >= 0 {
            self.entries[self.head as usize].prev = slot_i;
        } else {
            self.tail = slot_i;
        }
        self.head = slot_i;
    }

    #[inline]
    fn move_to_front(&mut self, slot: usize) {
        if self.head == slot as i32 {
            return;
        }
        self.unlink(slot);
        self.link_front(slot);
    }

    fn insert_new(&mut self, key: String, val: String) {
        if self.cap == 0 {
            return;
        }
        if self.size >= self.cap && self.tail >= 0 {
            let victim = self.tail as usize;
            let old_key = std::mem::replace(&mut self.entries[victim].key, key.clone());
            self.index.remove(&old_key);
            self.unlink(victim);
            self.entries[victim].val = val;
            self.index.insert(key, victim);
            self.link_front(victim);
            return;
        }
        let slot = if let Some(s) = self.free.pop() {
            let e = &mut self.entries[s];
            e.key = key.clone();
            e.val = val;
            e.prev = -1;
            e.next = -1;
            s
        } else {
            let s = self.entries.len();
            self.entries.push(Entry {
                key: key.clone(),
                val,
                prev: -1,
                next: -1,
            });
            s
        };
        self.index.insert(key, slot);
        self.link_front(slot);
        self.size += 1;
    }

    fn get_into(&mut self, key: &str, out: &mut Vec<u8>) -> bool {
        let Some(&slot) = self.index.get(key) else {
            return false;
        };
        self.move_to_front(slot);
        write_bulk(out, self.entries[slot].val.as_bytes());
        true
    }

    fn set(&mut self, key: &str, val: String) {
        if let Some(&slot) = self.index.get(key) {
            self.entries[slot].val = val;
            self.move_to_front(slot);
            return;
        }
        self.insert_new(key.to_owned(), val);
    }

    fn del(&mut self, key: &str) -> i64 {
        let Some(slot) = self.index.remove(key) else {
            return 0;
        };
        self.unlink(slot);
        self.entries[slot].key.clear();
        self.entries[slot].val.clear();
        self.free.push(slot);
        self.size -= 1;
        1
    }

    fn incr(&mut self, key: &str) -> Option<i64> {
        if let Some(&slot) = self.index.get(key) {
            let cur = parse_i64_strict(&self.entries[slot].val)?;
            if cur == i64::MAX {
                return None;
            }
            let nxt = cur + 1;
            self.entries[slot].val = nxt.to_string();
            self.move_to_front(slot);
            return Some(nxt);
        }
        self.insert_new(key.to_owned(), "1".to_string());
        Some(1)
    }

    fn flush(&mut self) {
        self.index.clear();
        self.entries.clear();
        self.free.clear();
        self.head = -1;
        self.tail = -1;
        self.size = 0;
    }
}

struct KvStore {
    shards: Vec<Mutex<Shard>>,
}

impl KvStore {
    fn new(max_keys: usize) -> Self {
        let per_shard = (max_keys / NUM_SHARDS).max(1);
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(Mutex::new(Shard::new(per_shard)));
        }
        Self { shards }
    }

    fn dbsize(&self) -> usize {
        let mut total = 0;
        for s in &self.shards {
            total += s.lock().unwrap().size;
        }
        total
    }

    fn flush(&self) {
        for s in &self.shards {
            s.lock().unwrap().flush();
        }
    }
}

#[inline]
fn find_crlf(buf: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let limit = buf.len().saturating_sub(1);
    while i < limit {
        if buf[i] == b'\r' && buf[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
fn parse_nonneg(buf: &[u8]) -> Option<usize> {
    if buf.is_empty() {
        return None;
    }
    let mut v: usize = 0;
    for &c in buf {
        if !c.is_ascii_digit() || v > 100_000_000 {
            return None;
        }
        v = v * 10 + (c - b'0') as usize;
    }
    Some(v)
}

#[inline]
fn classify_cmd(b: &[u8]) -> u8 {
    match b.len() {
        3 => {
            let a = [
                b[0].to_ascii_uppercase(),
                b[1].to_ascii_uppercase(),
                b[2].to_ascii_uppercase(),
            ];
            match &a {
                b"GET" => 1,
                b"SET" => 2,
                b"DEL" => 3,
                _ => 0,
            }
        }
        4 => {
            let a = [
                b[0].to_ascii_uppercase(),
                b[1].to_ascii_uppercase(),
                b[2].to_ascii_uppercase(),
                b[3].to_ascii_uppercase(),
            ];
            match &a {
                b"INCR" => 4,
                b"PING" => 5,
                _ => 0,
            }
        }
        6 if b.eq_ignore_ascii_case(b"DBSIZE") => 6,
        8 if b.eq_ignore_ascii_case(b"FLUSHALL") => 7,
        _ => 0,
    }
}

#[inline]
fn write_bulk(out: &mut Vec<u8>, val: &[u8]) {
    let _ = write!(out, "${}\r\n", val.len());
    out.extend_from_slice(val);
    out.extend_from_slice(b"\r\n");
}

#[inline]
fn write_int_reply(out: &mut Vec<u8>, val: i64) {
    let _ = write!(out, ":{val}\r\n");
}

fn process_buffer(buf: &[u8], store: &KvStore, out: &mut Vec<u8>) -> Option<usize> {
    let mut pos = 0;
    let n = buf.len();
    while pos < n {
        if buf[pos] != b'*' {
            return None;
        }
        let Some(line_end) = find_crlf(buf, pos + 1) else {
            break;
        };
        let argc = parse_nonneg(&buf[pos + 1..line_end])?;
        if argc == 0 || argc > 8 {
            return None;
        }
        let mut cur = line_end + 2;
        let mut spans: [(usize, usize); 3] = [(0, 0); 3];
        let mut incomplete = false;
        for ai in 0..argc {
            if cur >= n {
                incomplete = true;
                break;
            }
            if buf[cur] != b'$' {
                return None;
            }
            let Some(bl_end) = find_crlf(buf, cur + 1) else {
                incomplete = true;
                break;
            };
            let blen = parse_nonneg(&buf[cur + 1..bl_end])?;
            if blen > MAX_BULK_LEN {
                return None;
            }
            let p_start = bl_end + 2;
            let p_end = p_start + blen;
            if p_end + 2 > n {
                incomplete = true;
                break;
            }
            if buf[p_end] != b'\r' || buf[p_end + 1] != b'\n' {
                return None;
            }
            if ai < 3 {
                spans[ai] = (p_start, p_end);
            }
            cur = p_end + 2;
        }
        if incomplete {
            break;
        }

        let cmd = classify_cmd(&buf[spans[0].0..spans[0].1]);
        match cmd {
            1 => {
                if argc != 2 {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                } else {
                    let kb = &buf[spans[1].0..spans[1].1];
                    let key = std::str::from_utf8(kb).ok()?;
                    let sh = shard_index(kb);
                    if !store.shards[sh].lock().unwrap().get_into(key, out) {
                        out.extend_from_slice(b"$-1\r\n");
                    }
                }
            }
            2 => {
                if argc != 3 {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                } else {
                    let kb = &buf[spans[1].0..spans[1].1];
                    let vb = &buf[spans[2].0..spans[2].1];
                    let key = std::str::from_utf8(kb).ok()?;
                    let val = std::str::from_utf8(vb).ok()?.to_owned();
                    let sh = shard_index(kb);
                    store.shards[sh].lock().unwrap().set(key, val);
                    out.extend_from_slice(b"+OK\r\n");
                }
            }
            3 => {
                if argc != 2 {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                } else {
                    let kb = &buf[spans[1].0..spans[1].1];
                    let key = std::str::from_utf8(kb).ok()?;
                    let sh = shard_index(kb);
                    let removed = store.shards[sh].lock().unwrap().del(key);
                    write_int_reply(out, removed);
                }
            }
            4 => {
                if argc != 2 {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                } else {
                    let kb = &buf[spans[1].0..spans[1].1];
                    let key = std::str::from_utf8(kb).ok()?;
                    let sh = shard_index(kb);
                    match store.shards[sh].lock().unwrap().incr(key) {
                        Some(v) => write_int_reply(out, v),
                        None => {
                            out.extend_from_slice(
                                b"-ERR value is not an integer or out of range\r\n",
                            );
                        }
                    }
                }
            }
            5 => {
                if argc == 1 {
                    out.extend_from_slice(b"+PONG\r\n");
                } else if argc == 2 {
                    write_bulk(out, &buf[spans[1].0..spans[1].1]);
                } else {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                }
            }
            6 => {
                if argc != 1 {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                } else {
                    write_int_reply(out, store.dbsize() as i64);
                }
            }
            7 => {
                if argc != 1 {
                    out.extend_from_slice(b"-ERR wrong number of arguments\r\n");
                } else {
                    store.flush();
                    out.extend_from_slice(b"+OK\r\n");
                }
            }
            _ => out.extend_from_slice(b"-ERR unknown command\r\n"),
        }
        pos = cur;
    }
    Some(pos)
}

async fn serve(mut conn: TcpStream, store: Arc<KvStore>) {
    let mut in_buf = vec![0u8; READ_CHUNK];
    let mut out_buf = Vec::with_capacity(READ_CHUNK);
    let mut have = 0usize;
    loop {
        if have == in_buf.len() {
            if in_buf.len() >= MAX_BULK_LEN * 2 {
                return;
            }
            in_buf.resize(in_buf.len() * 2, 0);
        }
        let n = match conn.read(&mut in_buf[have..]).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        have += n;
        out_buf.clear();
        let Some(consumed) = process_buffer(&in_buf[..have], &store, &mut out_buf) else {
            return;
        };
        if consumed > 0 {
            if consumed < have {
                in_buf.copy_within(consumed..have, 0);
            }
            have -= consumed;
        }
        if !out_buf.is_empty() && conn.write_all(&out_buf).await.is_err() {
            return;
        }
    }
}

fn main() {
    let port: u16 = env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let max_keys: usize = env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_MAX_KEYS);

    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if let Some(n) = env::var("TOKIO_WORKERS").ok().and_then(|v| v.parse().ok()) {
        builder.worker_threads(n);
    }
    let rt = builder.enable_io().build().expect("tokio runtime");
    let store = Arc::new(KvStore::new(max_keys));
    rt.block_on(async move {
        let ln = match TcpListener::bind(format!("127.0.0.1:{port}")).await {
            Ok(ln) => ln,
            Err(e) => {
                eprintln!("listen failed: {e}");
                std::process::exit(1);
            }
        };
        println!("kv_server listening on 127.0.0.1:{port} max_keys={max_keys}");
        loop {
            let Ok((conn, _)) = ln.accept().await else {
                continue;
            };
            let _ = conn.set_nodelay(true);
            tokio::spawn(serve(conn, Arc::clone(&store)));
        }
    });
}
