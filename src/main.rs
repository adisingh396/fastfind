// fastfind - native file/folder search engine (Everything-style), no Everything needed.
//
// Backends:
//   walk : parallel FindFirstFileExW traversal over rayon (no admin). Captures
//          size + last-write time per entry for free.
//   mft  : NTFS $MFT enumeration via FSCTL_ENUM_USN_DATA (needs Administrator).
//          Size/mtime are not in USN records, so they are stat'd lazily only for
//          the entries a size/date filter or the output actually needs.
//
// Structured filtering (no path-regex gymnastics): ext, any_of (OR), all_of (AND),
// none_of (NOT), size + mtime bounds, plus built-in ignore rules (node_modules,
// .git, caches, TinyTeX, Steam, hashed cache filenames, ...) and a user exclude
// list. Output is structured JSON: per-hit {path,name,dir,ext,size,mtime} plus a
// dirs:{path:count} rollup for trivial grouping.
//
// Modes: one-shot CLI, `--serve` (resident index, JSON-per-line stdin protocol),
// `--mcp` (Model Context Protocol server over stdio), and `install` (register the
// MCP server into detected agents).
#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]

use std::env;
use std::ffi::c_void;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Instant, UNIX_EPOCH};

use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use rustc_hash::FxHashMap;
use serde_json::{json, Map, Value};

// ------------------------------- Win32 FFI -------------------------------
type DWORD = u32;
type BOOL = i32;
type HANDLE = isize;

const INVALID_HANDLE_VALUE: HANDLE = -1;
const GENERIC_READ: DWORD = 0x8000_0000;
const FILE_SHARE_RW: DWORD = 0x0000_0003;
const OPEN_EXISTING: DWORD = 3;
const FILE_ATTRIBUTE_DIRECTORY: DWORD = 0x10;
const FILE_ATTRIBUTE_REPARSE_POINT: DWORD = 0x400;
const ERROR_ACCESS_DENIED: DWORD = 5;
const ERROR_HANDLE_EOF: DWORD = 38;
const FindExInfoBasic: i32 = 1;
const FindExSearchNameMatch: i32 = 0;
const FIND_FIRST_EX_LARGE_FETCH: DWORD = 2;
const DRIVE_FIXED: u32 = 3;
const FSCTL_ENUM_USN_DATA: DWORD = 0x0009_00B3;
const FSCTL_QUERY_USN_JOURNAL: DWORD = 0x0009_00F4;
const MAX_USN: i64 = 0x7FFF_FFFF_FFFF_FFFF;

#[repr(C)]
struct FILETIME {
    low: DWORD,
    high: DWORD,
}

#[repr(C)]
struct WIN32_FIND_DATAW {
    dwFileAttributes: DWORD,
    ftCreationTime: FILETIME,
    ftLastAccessTime: FILETIME,
    ftLastWriteTime: FILETIME,
    nFileSizeHigh: DWORD,
    nFileSizeLow: DWORD,
    dwReserved0: DWORD,
    dwReserved1: DWORD,
    cFileName: [u16; 260],
    cAlternateFileName: [u16; 14],
}

extern "system" {
    fn GetLastError() -> DWORD;
    fn CloseHandle(h: HANDLE) -> BOOL;
    fn CreateFileW(name: *const u16, access: DWORD, share: DWORD, sec: *mut c_void,
                   disp: DWORD, flags: DWORD, templ: HANDLE) -> HANDLE;
    fn DeviceIoControl(h: HANDLE, code: DWORD, inbuf: *const c_void, insize: DWORD,
                       outbuf: *mut c_void, outsize: DWORD, ret: *mut DWORD,
                       ov: *mut c_void) -> BOOL;
    fn FindFirstFileExW(name: *const u16, level: i32, data: *mut WIN32_FIND_DATAW,
                        op: i32, filter: *mut c_void, flags: DWORD) -> HANDLE;
    fn FindNextFileW(h: HANDLE, data: *mut WIN32_FIND_DATAW) -> BOOL;
    fn FindClose(h: HANDLE) -> BOOL;
    fn GetLogicalDrives() -> DWORD;
    fn GetDriveTypeW(root: *const u16) -> u32;
    fn GetVolumeInformationW(root: *const u16, vol: *mut u16, volsz: DWORD, ser: *mut DWORD,
                             mcl: *mut DWORD, flags: *mut DWORD, fs: *mut u16, fssz: DWORD) -> BOOL;
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wstr(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// FILETIME (100ns ticks since 1601) -> unix seconds. 0 => unknown.
fn ft_to_unix(low: u32, high: u32) -> i64 {
    let ticks = ((high as u64) << 32) | (low as u64);
    if ticks == 0 {
        return 0;
    }
    (ticks / 10_000_000) as i64 - 11_644_473_600
}

// A raw index entry before finalization: (full_path, is_dir, size, mtime_unix).
type Raw = (String, bool, u64, i64);

// -------------------------- Volume enumeration ---------------------------
fn fs_type(drive: &str) -> String {
    let root = to_wide(&format!("{}\\", drive));
    let mut fsbuf = [0u16; 64];
    let mut volbuf = [0u16; 64];
    let (mut ser, mut mcl, mut fl) = (0u32, 0u32, 0u32);
    let ok = unsafe {
        GetVolumeInformationW(root.as_ptr(), volbuf.as_mut_ptr(), 64, &mut ser, &mut mcl,
                              &mut fl, fsbuf.as_mut_ptr(), 64)
    };
    if ok != 0 { wstr(&fsbuf) } else { String::new() }
}

fn drives_of_type(want_ntfs: bool) -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) != 0 {
            let drive = format!("{}:", (b'A' + i as u8) as char);
            let root = to_wide(&format!("{}\\", drive));
            if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED
                && (!want_ntfs || fs_type(&drive) == "NTFS")
            {
                out.push(drive);
            }
        }
    }
    out
}

fn ntfs_drives() -> Vec<String> {
    drives_of_type(true)
}

fn fixed_roots() -> Vec<String> {
    drives_of_type(false)
}

// ---------------------------- Walk backend -------------------------------
fn normalize_root(r: &str) -> String {
    r.replace('/', "\\").trim_end_matches('\\').to_string()
}

fn walk_dir<'scope>(s: &rayon::Scope<'scope>, dir: String, root: String, tx: Sender<Vec<Raw>>,
                    seen: &'scope AtomicUsize, cap: usize, index_ignores: bool) {
    let search = to_wide(&format!("\\\\?\\{}\\*", dir));
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let h = unsafe {
        FindFirstFileExW(search.as_ptr(), FindExInfoBasic, &mut data,
                         FindExSearchNameMatch, std::ptr::null_mut(), FIND_FIRST_EX_LARGE_FETCH)
    };
    if h == INVALID_HANDLE_VALUE {
        return;
    }
    let mut local: Vec<Raw> = Vec::new();
    let mut subdirs = Vec::new();
    loop {
        let name = wstr(&data.cFileName);
        if name != "." && name != ".." {
            let is_dir = data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            let is_reparse = data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
            let full = format!("{}\\{}", dir, name);
            // With --index-ignores a matching entry is neither stored nor descended
            // into: the whole tree stays out of RAM. Ignores are matched against the
            // part of the path below the indexed root, so a root that itself sits
            // under e.g. ...\Temp\ is still searchable rather than pruned wholesale.
            let rel = if full.len() >= root.len() { &full[root.len()..] } else { full.as_str() };
            if !(index_ignores && default_ignored(rel)) {
                let size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                let mtime = ft_to_unix(data.ftLastWriteTime.low, data.ftLastWriteTime.high);
                if is_dir && !is_reparse {
                    subdirs.push(full.clone());
                }
                local.push((full, is_dir, if is_dir { 0 } else { size }, mtime));
            }
        }
        if unsafe { FindNextFileW(h, &mut data) } == 0 {
            break;
        }
    }
    unsafe { FindClose(h) };
    let count = local.len();
    let _ = tx.send(local);
    // Once the cap is reached, stop spawning: in-flight directories drain out and
    // the walk ends instead of indexing the rest of the machine.
    if cap > 0 && seen.fetch_add(count, Ordering::Relaxed) + count >= cap {
        return;
    }
    for sub in subdirs {
        let t = tx.clone();
        let r = root.clone();
        s.spawn(move |s| walk_dir(s, sub, r, t, seen, cap, index_ignores));
    }
}

fn build_walk(roots: &[String], threads: usize, cap: usize, index_ignores: bool) -> Vec<Raw> {
    let (tx, rx) = std::sync::mpsc::channel::<Vec<Raw>>();
    let seen = AtomicUsize::new(0);
    // Drain on a separate thread while the walk runs, so hitting the cap stops the
    // walk early instead of after the whole machine has been collected.
    let collector = std::thread::spawn(move || {
        let mut all = Vec::new();
        for v in rx {
            all.extend(v);
            if cap > 0 && all.len() >= cap {
                all.truncate(cap);
                break;
            }
        }
        all
    });
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
    let seen_ref = &seen;
    pool.scope(|s| {
        for r in roots {
            let dir = normalize_root(r);
            let t = tx.clone();
            let root = dir.clone();
            s.spawn(move |s| walk_dir(s, dir, root, t, seen_ref, cap, index_ignores));
        }
    });
    drop(tx);
    collector.join().unwrap_or_default()
}

// ----------------------------- MFT backend -------------------------------
fn rd_u16(b: &[u8], o: usize) -> u16 { u16::from_le_bytes([b[o], b[o + 1]]) }
fn rd_u32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }
fn rd_u64(b: &[u8], o: usize) -> u64 { u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) }

fn parse_usn(b: &[u8], nodes: &mut FxHashMap<u64, (String, u64, bool)>) {
    let n = b.len();
    let mut off = 8usize;
    while off + 60 <= n {
        let reclen = rd_u32(b, off) as usize;
        if reclen == 0 || off + reclen > n {
            break;
        }
        if rd_u16(b, off + 4) == 2 {
            let frn = rd_u64(b, off + 8);
            let parent = rd_u64(b, off + 16);
            let attrs = rd_u32(b, off + 52);
            let fnlen = rd_u16(b, off + 56) as usize;
            let fnoff = rd_u16(b, off + 58) as usize;
            let start = off + fnoff;
            if start + fnlen <= n {
                let name_u16: Vec<u16> = b[start..start + fnlen]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                nodes.insert(frn, (String::from_utf16_lossy(&name_u16), parent,
                                   attrs & FILE_ATTRIBUTE_DIRECTORY != 0));
            }
        }
        off += reclen;
    }
}

fn resolve(frn: u64, drive: &str, nodes: &FxHashMap<u64, (String, u64, bool)>,
           cache: &mut FxHashMap<u64, String>) -> String {
    if let Some(s) = cache.get(&frn) {
        return s.clone();
    }
    let mut chain: Vec<(u64, String)> = Vec::new();
    let mut cur = frn;
    let base;
    loop {
        if let Some(s) = cache.get(&cur) {
            base = s.clone();
            break;
        }
        match nodes.get(&cur) {
            None => {
                base = drive.to_string();
                break;
            }
            Some((name, parent, _)) => {
                if *parent == cur || !nodes.contains_key(parent) {
                    let p = format!("{}\\{}", drive, name);
                    cache.insert(cur, p.clone());
                    base = p;
                    break;
                }
                chain.push((cur, name.clone()));
                cur = *parent;
            }
        }
    }
    let mut acc = base;
    for (node_frn, name) in chain.iter().rev() {
        acc = format!("{}\\{}", acc, name);
        // Only directories are worth memoizing: every entry below one shares its
        // prefix, whereas a file's own path is looked up once. Memoizing every
        // node turned this cache into a second full copy of the path set.
        if nodes.get(node_frn).map(|(_, _, d)| *d).unwrap_or(false) {
            cache.insert(*node_frn, acc.clone());
        }
    }
    acc
}

fn query_next_usn(h: HANDLE) -> i64 {
    let mut out = [0u8; 80];
    let mut ret: DWORD = 0;
    let ok = unsafe {
        DeviceIoControl(h, FSCTL_QUERY_USN_JOURNAL, std::ptr::null(), 0,
                        out.as_mut_ptr() as *mut c_void, 80, &mut ret, std::ptr::null_mut())
    };
    if ok == 0 {
        return MAX_USN;
    }
    let next = rd_u64(&out, 16) as i64;
    if next > 0 { next } else { MAX_USN }
}

fn build_mft(drive: &str, cap: usize, index_ignores: bool) -> Result<Index, DWORD> {
    let path = to_wide(&format!("\\\\.\\{}", drive));
    let h = unsafe {
        CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_RW, std::ptr::null_mut(),
                    OPEN_EXISTING, 0, 0)
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(unsafe { GetLastError() });
    }
    let high = query_next_usn(h);
    let mut nodes: FxHashMap<u64, (String, u64, bool)> = FxHashMap::default();
    let bufsize = 1usize << 18;
    let mut buf = vec![0u8; bufsize];
    let mut start: u64 = 0;
    loop {
        let mut med = [0u8; 24];
        med[0..8].copy_from_slice(&start.to_le_bytes());
        med[16..24].copy_from_slice(&high.to_le_bytes());
        let mut ret: DWORD = 0;
        let ok = unsafe {
            DeviceIoControl(h, FSCTL_ENUM_USN_DATA, med.as_ptr() as *const c_void, 24,
                            buf.as_mut_ptr() as *mut c_void, bufsize as DWORD, &mut ret,
                            std::ptr::null_mut())
        };
        if ok == 0 {
            let e = unsafe { GetLastError() };
            unsafe { CloseHandle(h) };
            if e == ERROR_HANDLE_EOF {
                break;
            }
            return Err(e);
        }
        let n = ret as usize;
        if n <= 8 {
            break;
        }
        start = rd_u64(&buf, 0);
        parse_usn(&buf[..n], &mut nodes);
    }
    unsafe { CloseHandle(h) };
    let mut cache: FxHashMap<u64, String> = FxHashMap::default();
    // USN carries no size/mtime -> 0 (stat'd lazily when a filter/output needs it).
    // Push straight into the arena rather than materialising a Vec<Raw> copy that
    // would live alongside the node map.
    let mut idx = Index::with_capacity(nodes.len(), nodes.len().saturating_mul(128));
    for (&frn, (_n, _p, is_dir)) in &nodes {
        let full = resolve(frn, drive, &nodes, &mut cache);
        if index_ignores && default_ignored(&full) {
            continue;
        }
        idx.push(&full, *is_dir, 0u64, 0i64);
        if cap > 0 && idx.len() >= cap {
            break;
        }
    }
    Ok(idx)
}

// ------------------------------ Index type -------------------------------
// Every path lives in one contiguous `arena`; an entry is an (offset, len) slice
// of it. Against one String per path this drops the 24-byte String header, the
// per-allocation heap header + rounding, and - because matching lowercases on
// the fly (see ci_contains) - the second lowercased copy of every path a
// `full_lo` field would have to keep. Path text is ~80% of the footprint, so
// that is where the entire win is.
#[derive(Default)]
struct Index {
    arena: String,
    off: Vec<u32>,   // byte offset of the path in `arena`
    len: Vec<u16>,   // path length in bytes (Windows paths cap out far below u16)
    flags: Vec<u8>,  // bit0 = directory
    size: Vec<u64>,
    mtime: Vec<i64>, // unix secs; 0 = unknown (MFT), triggers a lazy stat when needed
}

const F_DIR: u8 = 1;

impl Index {
    fn with_capacity(n: usize, bytes: usize) -> Index {
        Index {
            arena: String::with_capacity(bytes),
            off: Vec::with_capacity(n),
            len: Vec::with_capacity(n),
            flags: Vec::with_capacity(n),
            size: Vec::with_capacity(n),
            mtime: Vec::with_capacity(n),
        }
    }

    fn len(&self) -> usize {
        self.off.len()
    }

    fn push(&mut self, full: &str, is_dir: bool, size: u64, mtime: i64) {
        // A path longer than u16::MAX cannot occur on Windows (max ~32k chars); skip
        // rather than truncate if one ever shows up. Same for an arena that would
        // overflow the u32 offsets.
        if full.len() > u16::MAX as usize || self.arena.len() + full.len() > u32::MAX as usize {
            return;
        }
        self.off.push(self.arena.len() as u32);
        self.len.push(full.len() as u16);
        self.arena.push_str(full);
        self.flags.push(if is_dir { F_DIR } else { 0 });
        self.size.push(size);
        self.mtime.push(mtime);
    }

    // Fold another index (a second drive) into this one, rebasing its offsets.
    fn append(&mut self, other: Index) {
        let base = self.arena.len() as u32;
        self.arena.push_str(&other.arena);
        self.off.extend(other.off.iter().map(|o| o + base));
        self.len.extend_from_slice(&other.len);
        self.flags.extend_from_slice(&other.flags);
        self.size.extend_from_slice(&other.size);
        self.mtime.extend_from_slice(&other.mtime);
    }

    fn full(&self, i: usize) -> &str {
        let o = self.off[i] as usize;
        &self.arena[o..o + self.len[i] as usize]
    }

    fn ev(&self, i: usize) -> Ev<'_> {
        Ev {
            full: self.full(i),
            is_dir: self.flags[i] & F_DIR != 0,
            size: self.size[i],
            mtime: self.mtime[i],
        }
    }
}

// A borrowed view of one entry: what every filter predicate works against.
// Keeping the field names aligned with the old struct keeps the predicates
// below unchanged in shape.
#[derive(Clone, Copy)]
struct Ev<'a> {
    full: &'a str,
    is_dir: bool,
    size: u64,
    mtime: i64,
}

impl Ev<'_> {
    fn name(&self) -> &str {
        leaf(self.full)
    }
    fn dir(&self) -> &str {
        parent(self.full)
    }
}

// Case-insensitive substring test, allocation-free for ASCII (which is
// effectively every real path). Non-ASCII falls back to the full Unicode
// lowercasing the old `full_lo` field precomputed, so semantics do not change.
fn ci_contains(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    if hay.is_ascii() && needle.is_ascii() {
        let h = hay.as_bytes();
        let n = needle.as_bytes();
        let last = h.len() - n.len();
        for i in 0..=last {
            if h[i].eq_ignore_ascii_case(&n[0]) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
        }
        return false;
    }
    hay.to_lowercase().contains(needle)
}

fn leaf(path: &str) -> &str {
    match path.rfind('\\') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

fn parent(path: &str) -> &str {
    match path.rfind('\\') {
        Some(i) => &path[..i],
        None => "",
    }
}

fn ext_lower(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => name[i + 1..].to_lowercase(),
        _ => String::new(),
    }
}

fn stat_meta(path: &str) -> (u64, i64) {
    match std::fs::metadata(path) {
        Ok(m) => {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            (m.len(), mtime)
        }
        Err(_) => (0, 0),
    }
}

fn eff_meta(e: &Ev) -> (u64, i64) {
    if e.mtime != 0 {
        (e.size, e.mtime)
    } else {
        stat_meta(e.full)
    }
}

// Flatten the raw (path, is_dir, size, mtime) tuples into the arena-backed index.
// The arena is pre-sized to the exact byte total, so it never reallocates.
fn build_index(v: Vec<Raw>) -> Index {
    let bytes: usize = v.iter().map(|r| r.0.len()).sum();
    let mut idx = Index::with_capacity(v.len(), bytes);
    for (full, is_dir, size, mtime) in &v {
        idx.push(full, *is_dir, *size, *mtime);
    }
    idx
}

// ------------------------------ Matching ---------------------------------
fn glob_to_regex(glob: &str) -> String {
    let mut s = String::with_capacity(glob.len() + 4);
    s.push('^');
    for c in glob.chars() {
        match c {
            '*' => s.push_str(".*"),
            '?' => s.push('.'),
            c => s.push_str(&regex::escape(&c.to_string())),
        }
    }
    s.push('$');
    s
}

enum Matcher {
    MatchAll,
    Substr(String),
    Re(Regex),
}

impl Matcher {
    fn new(query: &str, regex: bool, case: bool) -> Result<Matcher, String> {
        if query.is_empty() {
            return Ok(Matcher::MatchAll);
        }
        if regex {
            let re = RegexBuilder::new(query).case_insensitive(!case).build()
                .map_err(|e| format!("bad regex: {}", e))?;
            return Ok(Matcher::Re(re));
        }
        if query.contains('*') || query.contains('?') {
            let re = RegexBuilder::new(&glob_to_regex(query)).case_insensitive(!case).build()
                .map_err(|e| format!("bad glob: {}", e))?;
            return Ok(Matcher::Re(re));
        }
        Ok(Matcher::Substr(query.to_lowercase()))
    }

    fn hit(&self, e: &Ev, match_path: bool) -> bool {
        match self {
            Matcher::MatchAll => true,
            Matcher::Substr(q) => {
                let hay = if match_path { e.full } else { e.name() };
                ci_contains(hay, q)
            }
            Matcher::Re(re) => {
                let hay = if match_path { e.full } else { e.name() };
                re.is_match(hay)
            }
        }
    }
}

// Built-in ignore substrings (matched against the lowercased full path).
const DEFAULT_IGNORES: &[&str] = &[
    "\\node_modules\\", "\\.git\\", "\\$recycle.bin\\", "\\cache\\", "\\caches\\",
    "\\.cache\\", ".facache", ".texcache", "\\tinytex\\", "\\steam\\",
    "\\appdata\\local\\temp\\",
];

// Whole-token containment: `term` must be bounded by non-alphanumeric chars (or
// string edges), so "toc" matches "\toc\" or "unit-toc.pdf" but NOT "CGMWTOCT".
fn contains_token(hay: &str, term: &str) -> bool {
    if term.is_empty() {
        return true;
    }
    let hb = hay.as_bytes();
    for (i, _) in hay.match_indices(term) {
        let before = i == 0 || !hb[i - 1].is_ascii_alphanumeric();
        let after_idx = i + term.len();
        let after = after_idx >= hb.len() || !hb[after_idx].is_ascii_alphanumeric();
        if before && after {
            return true;
        }
    }
    false
}

// Case-insensitive whole-token containment. Same contract as contains_token, but
// without needing a pre-lowercased copy of the haystack.
fn ci_contains_token(hay: &str, term: &str) -> bool {
    if term.is_empty() {
        return true;
    }
    if hay.len() < term.len() {
        return false;
    }
    if hay.is_ascii() && term.is_ascii() {
        let h = hay.as_bytes();
        let t = term.as_bytes();
        let last = h.len() - t.len();
        for i in 0..=last {
            if h[i].eq_ignore_ascii_case(&t[0]) && h[i..i + t.len()].eq_ignore_ascii_case(t) {
                let before = i == 0 || !h[i - 1].is_ascii_alphanumeric();
                let after_idx = i + t.len();
                let after = after_idx >= h.len() || !h[after_idx].is_ascii_alphanumeric();
                if before && after {
                    return true;
                }
            }
        }
        return false;
    }
    contains_token(&hay.to_lowercase(), term)
}

fn has_term(hay: &str, term: &str, whole_word: bool) -> bool {
    if whole_word {
        ci_contains_token(hay, term)
    } else {
        ci_contains(hay, term)
    }
}

struct Filter {
    matcher: Matcher,
    match_path: bool,
    whole_word: bool,
    exts: Vec<String>,
    root: Option<Regex>,
    all_of: Vec<String>,
    any_of: Vec<String>,
    none_of: Vec<String>,
    excludes: Vec<String>,
    hash_re: Option<Regex>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    modified_after: Option<i64>,
}

impl Filter {
    fn needs_meta(&self) -> bool {
        self.min_size.is_some() || self.max_size.is_some() || self.modified_after.is_some()
    }

    // Cheap, allocation-free predicate (no filesystem access).
    fn cheap_pass(&self, e: &Ev) -> bool {
        if let Some(root) = &self.root {
            if !root.is_match(e.full) {
                return false;
            }
        }
        for ex in &self.excludes {
            if ci_contains(e.full, ex) {
                return false;
            }
        }
        if let Some(re) = &self.hash_re {
            if re.is_match(e.name()) {
                return false;
            }
        }
        if !self.exts.is_empty() {
            if e.is_dir {
                return false;
            }
            let ex = ext_lower(e.name());
            if !self.exts.iter().any(|x| *x == ex) {
                return false;
            }
        }
        if !self.matcher.hit(e, self.match_path) {
            return false;
        }
        for t in &self.all_of {
            if !has_term(e.full, t, self.whole_word) {
                return false;
            }
        }
        if !self.any_of.is_empty()
            && !self.any_of.iter().any(|t| has_term(e.full, t, self.whole_word))
        {
            return false;
        }
        for t in &self.none_of {
            if has_term(e.full, t, self.whole_word) {
                return false;
            }
        }
        true
    }

    // Size/date predicate; may stat (only reached for cheap-pass candidates).
    fn meta_pass(&self, e: &Ev) -> bool {
        let (size, mtime) = eff_meta(e);
        if !e.is_dir {
            if let Some(mn) = self.min_size {
                if size < mn {
                    return false;
                }
            }
            if let Some(mx) = self.max_size {
                if size > mx {
                    return false;
                }
            }
        }
        if let Some(after) = self.modified_after {
            if mtime < after {
                return false;
            }
        }
        true
    }
}

struct QueryResult {
    total: usize,
    folders: usize,
    files: usize,
    hits: Vec<usize>, // indices into the Index
    dirs: Vec<(String, usize)>,
}

fn run_query(index: &Index, f: &Filter, limit: usize, offset: usize) -> QueryResult {
    let cand: Vec<usize> = (0..index.len())
        .into_par_iter()
        .filter(|&i| f.cheap_pass(&index.ev(i)))
        .collect();
    let matches: Vec<usize> = if f.needs_meta() {
        cand.into_par_iter()
            .filter(|&i| f.meta_pass(&index.ev(i)))
            .collect()
    } else {
        cand
    };
    let total = matches.len();
    let folders = matches.iter().filter(|&&i| index.flags[i] & F_DIR != 0).count();
    let files = total - folders;

    let mut dir_counts: FxHashMap<&str, usize> = FxHashMap::default();
    for &i in &matches {
        *dir_counts.entry(parent(index.full(i))).or_insert(0) += 1;
    }
    let mut dirs: Vec<(String, usize)> = dir_counts.into_iter().map(|(d, c)| (d.to_string(), c)).collect();
    dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    dirs.truncate(100);

    let take = if limit == 0 { usize::MAX } else { limit };
    let hits: Vec<usize> = matches.into_iter().skip(offset).take(take).collect();
    QueryResult { total, folders, files, hits, dirs }
}

// --------------------------- Filter construction -------------------------
fn str_array(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|e| e.as_str()).map(|s| s.to_lowercase()).collect())
        .unwrap_or_default()
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_date(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(n) = s.parse::<i64>() {
        return Some(n); // already unix seconds
    }
    let parts: Vec<&str> = s.split(['-', '/', 'T', ' ', ':']).collect();
    if parts.len() >= 3 {
        let y: i64 = parts[0].parse().ok()?;
        let m: i64 = parts[1].parse().ok()?;
        let d: i64 = parts[2].parse().ok()?;
        return Some(days_from_civil(y, m, d) * 86400);
    }
    None
}

#[cfg(test)]
mod root_tests {
    use super::*;

    fn matches(req: Value, path: &str) -> bool {
        let (filter, _, _) = filter_from_value(&req).unwrap();
        filter.cheap_pass(&Ev { full: path, is_dir: false, size: 0, mtime: 0 })
    }

    #[test]
    fn root_stops_at_a_directory_boundary() {
        let req = json!({"root": "C:/work/app.v1"});
        assert!(matches(req.clone(), r"c:\Work\App.v1\main.rs"));
        assert!(!matches(req.clone(), r"C:\work\app.v1-old\main.rs"));
        assert!(!matches(req, r"C:\work\appXv1\main.rs"));
    }

    #[test]
    fn empty_path_does_not_expand_to_the_entire_index() {
        assert!(filter_from_value(&json!({"root": "/"})).is_err());
        assert!(filter_from_value(&json!({"root": ["C:/one", ""]})).is_err());
    }

    #[test]
    fn repeated_roots_accept_either_tree_and_still_apply_terms() {
        let req = json!({"root": ["C:/one/", "D:/two"], "all_of": ["src"], "whole_word": true});
        assert!(matches(req.clone(), r"C:\one\src\a.rs"));
        assert!(matches(req.clone(), r"D:\two\src\b.rs"));
        assert!(!matches(req.clone(), r"D:\two\docs\b.rs"));
        assert!(!matches(req, r"D:\three\src\b.rs"));
    }
}

// Build a Filter + (limit, offset) from a JSON request object (shared by CLI,
// serve and MCP).
fn filter_from_value(v: &Value) -> Result<(Filter, usize, usize), String> {
    let query = v.get("query").and_then(|q| q.as_str()).unwrap_or("");
    let regex = v.get("regex").and_then(|b| b.as_bool()).unwrap_or(false);
    let case = v.get("case").and_then(|b| b.as_bool()).unwrap_or(false);
    let match_path = v.get("match_path").and_then(|b| b.as_bool()).unwrap_or(false);
    let matcher = Matcher::new(query, regex, case)?;

    let exts: Vec<String> = str_array(v, "ext")
        .into_iter()
        .map(|e| e.trim_start_matches('.').to_string())
        .filter(|e| !e.is_empty())
        .collect();

    let mut excludes = str_array(v, "exclude");
    let no_default = v.get("no_default_ignores").and_then(|b| b.as_bool()).unwrap_or(false);
    let hash_re = if no_default {
        None
    } else {
        for ig in DEFAULT_IGNORES {
            excludes.push(ig.to_string());
        }
        // hashed cache filenames, e.g. Tectonic's 64-hex sha256 PDFs. This used to
        // match against a pre-lowercased path; case-insensitive over the original
        // path selects exactly the same names.
        RegexBuilder::new(r"^[0-9a-f]{16,}(\.[0-9a-z0-9]+)?$")
            .case_insensitive(true)
            .build()
            .ok()
    };

    let limit = v.get("max_results").and_then(|n| n.as_u64()).unwrap_or(100) as usize;
    let offset = v.get("offset").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
    let modified_after = v
        .get("modified_after")
        .and_then(|x| x.as_str())
        .and_then(parse_date)
        .or_else(|| v.get("modified_after").and_then(|n| n.as_i64()));
    // Repeated --root flags select alternative directory trees. Keep them
    // independent of all_of and whole_word, which apply to search terms.
    let roots = match v.get("root") {
        Some(Value::Array(a)) => a.as_slice(),
        Some(Value::Null) | None => &[],
        Some(value) => std::slice::from_ref(value),
    };
    let mut paths = Vec::new();
    for value in roots {
        let path = normalize_root(value.as_str().ok_or("expected a directory path for root")?);
        if path.is_empty() {
            return Err("root must include a directory or drive".into());
        }
        paths.push(regex::escape(&path));
    }
    let root = if paths.is_empty() {
        None
    } else {
        let pattern = format!(r"^(?:{})(?:\\|$)", paths.join("|"));
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .build()
            .map_err(|e| e.to_string())?;
        Some(re)
    };

    Ok((
        Filter {
            matcher,
            match_path,
            whole_word: v.get("whole_word").and_then(|b| b.as_bool()).unwrap_or(false),
            exts,
            root,
            all_of: str_array(v, "all_of"),
            any_of: str_array(v, "any_of"),
            none_of: str_array(v, "none_of"),
            excludes,
            hash_re,
            min_size: v.get("min_size").and_then(|n| n.as_u64()),
            max_size: v.get("max_size").and_then(|n| n.as_u64()),
            modified_after,
        },
        limit,
        offset,
    ))
}

// ------------------------------- Output ----------------------------------
fn result_json(backend: &str, index: &Index, r: &QueryResult, offset: usize) -> Value {
    let results: Vec<Value> = r
        .hits
        .iter()
        .map(|&i| {
            let e = index.ev(i);
            let (size, mtime) = eff_meta(&e);
            let name = e.name();
            json!({
                "path": e.full,
                "name": name,
                "dir": e.dir(),
                "ext": ext_lower(name),
                "size": size,
                "mtime": mtime,
                "is_folder": e.is_dir,
            })
        })
        .collect();
    let mut dirs = Map::new();
    for (d, c) in &r.dirs {
        dirs.insert(d.clone(), json!(c));
    }
    json!({
        "backend": backend,
        "total": r.total,
        "folders": r.folders,
        "files": r.files,
        "offset": offset,
        "count": r.hits.len(),
        "results": results,
        "dirs": Value::Object(dirs),
    })
}

// ------------------------------- Content grep ----------------------------
#[derive(Clone)]
struct GrepHit {
    path: String,
    line_no: usize,
    line: String,
}

#[derive(Clone)]
struct FileHit {
    path: String,
    line_no: usize,
    line: String,
}

struct GrepOpts {
    max_file_size: u64,
    max_scan_bytes: usize,
    per_file_cap: usize,
    limit: usize,
    max_files: usize,
    io_threads: usize,
    budget: std::time::Duration,
    files_only: bool,
    group_by_dir: bool,
    skip_deps: bool,
    narrowed: bool,
}

enum GrepData {
    Lines(Vec<GrepHit>),
    Files(Vec<FileHit>),
}

struct GrepResult {
    pattern: String,
    candidates: usize,
    files_scanned: usize,
    files_matched: usize,
    total: usize,
    truncated: bool,
    scanned_capped: bool,
    timed_out: bool,
    complete: bool,
    group_by_dir: bool,
    deps_skipped: bool,
    narrowed: bool,
    by_dir: Vec<(String, usize)>,
    data: GrepData,
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}

// Package-manager / tooling trees that content grep skips by default (skip_deps).
// They hold third-party or generated code, not the user's own; scanning them is
// what turns "which files import X" into a minutes-long whole-disk read.
const DEP_SEGMENTS: [&str; 10] = [
    "\\site-packages\\", "\\dist-packages\\", "\\node_modules\\", "\\.venv\\",
    "\\venv\\", "\\__pycache__\\", "\\.tox\\", "\\.git\\", ".egg-info\\", ".dist-info\\",
];
fn is_dep_path(full: &str) -> bool {
    if DEP_SEGMENTS.iter().any(|s| ci_contains(full, s)) {
        return true;
    }
    // CPython standard library: ...\pythonNN\lib\... - never first-party, but guard
    // against an unrelated user folder literally named "lib".
    ci_contains(full, "\\lib\\") && (ci_contains(full, "\\python3") || ci_contains(full, "\\python2"))
}

// Read at most `cap` bytes (0 = whole file). Most content matches - imports in
// particular - live near the top, so a head cap bounds the cost of the rare
// multi-MB generated file without changing results in practice.
fn read_capped(path: &str, cap: usize) -> Option<Vec<u8>> {
    let f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    if cap == 0 {
        let mut f = f;
        f.read_to_end(&mut buf).ok()?;
    } else {
        f.take(cap as u64).read_to_end(&mut buf).ok()?;
    }
    Some(buf)
}

// Compile a content matcher + read/scan options from a JSON request.
fn grep_regex(v: &Value) -> Result<(Regex, GrepOpts), String> {
    let pattern = v.get("pattern").and_then(|p| p.as_str()).unwrap_or("");
    if pattern.is_empty() {
        return Err("pattern is required".into());
    }
    let is_regex = v.get("regex").and_then(|b| b.as_bool()).unwrap_or(false);
    let ignore_case = v.get("ignore_case").and_then(|b| b.as_bool()).unwrap_or(true);
    let whole_word = v.get("whole_word").and_then(|b| b.as_bool()).unwrap_or(false);
    let mut pat = if is_regex { pattern.to_string() } else { regex::escape(pattern) };
    if whole_word {
        pat = format!(r"\b(?:{})\b", pat);
    }
    let re = RegexBuilder::new(&pat)
        .case_insensitive(ignore_case)
        .build()
        .map_err(|e| format!("bad pattern: {}", e))?;
    let group_by_dir = v.get("group_by_dir").and_then(|b| b.as_bool()).unwrap_or(false);
    let files_only = group_by_dir || v.get("files_only").and_then(|b| b.as_bool()).unwrap_or(false);
    let max_file_size = v.get("max_file_size").and_then(|n| n.as_u64()).unwrap_or(0);
    let max_scan_bytes = v.get("max_scan_bytes").and_then(|n| n.as_u64()).unwrap_or(1_048_576) as usize;
    let per_file_cap = v.get("per_file_cap").and_then(|n| n.as_u64()).unwrap_or(50) as usize;
    let max_files = v.get("max_files").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
    let io_threads = (v.get("io_threads").and_then(|n| n.as_u64()).unwrap_or(48) as usize).clamp(1, 256);
    // The budget ceiling stays below the MCP transport timeout so no caller
    // argument can ever blow the transport. Default ceiling 25s (safe under the
    // 30s MCP default); a deployment that raised the client timeout can raise
    // this via FASTFIND_MAX_BUDGET so a fully-cold whole-machine scan finishes in
    // one call. The default budget uses (ceiling - 3) so the reply lands before
    // the ceiling; passed values are capped at the ceiling.
    let max_budget = std::env::var("FASTFIND_MAX_BUDGET").ok()
        .and_then(|s| s.parse::<u64>().ok()).unwrap_or(25).clamp(1, 600);
    let safe_default = max_budget.saturating_sub(3).max(1);
    let budget_secs = v.get("time_budget_secs").and_then(|n| n.as_u64()).unwrap_or(safe_default).min(max_budget);
    let req_limit = v.get("max_results").and_then(|n| n.as_u64()).unwrap_or(0) as usize;
    let limit = if req_limit > 0 { req_limit } else if files_only { 5000 } else { 500 };
    let skip_deps = !v.get("include_deps").and_then(|b| b.as_bool()).unwrap_or(false)
        && v.get("skip_deps").and_then(|b| b.as_bool()).unwrap_or(true);
    // Did the caller narrow the scan at all? A no-filter grep reads every text
    // file on the machine; the partial note calls that out so the client can
    // deliberately restart with ext/root instead of resuming a huge scan.
    let has = |k: &str| v.get(k).and_then(|a| a.as_array())
        .map(|a| !a.is_empty()).unwrap_or(false);
    let narrowed = has("ext") || has("all_of") || has("any_of")
        || v.get("root").and_then(|s| s.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
    Ok((re, GrepOpts {
        max_file_size, max_scan_bytes, per_file_cap, limit, max_files, io_threads,
        budget: std::time::Duration::from_secs(budget_secs), files_only, group_by_dir, skip_deps, narrowed,
    }))
}

// Resumable partial-scan state, persisted per exact call: a bitmap of which
// candidates were already read plus every hit found so far. A re-call with
// identical arguments continues the scan instead of restarting it, so partial
// results genuinely accumulate server-side until complete:true.
struct GrepResume {
    bits: Vec<u64>,       // bit pos (into cands) set = candidate already read
    files: Vec<FileHit>,  // merged file hits (files_only mode)
    lines: Vec<GrepHit>,  // merged line hits (line mode)
    files_only: bool,
    idx_len: usize,       // guards below: the index is rebuilt per process, so
    first_path: String,   // a state file from a walk with a different candidate
    last_path: String,    // order must never be applied to this one.
}

fn run_grep(index: &Index, f: &Filter, re: &Regex, o: &GrepOpts, resume: Option<GrepResume>)
    -> (GrepResult, GrepResume)
{
    let mut cands: Vec<usize> = (0..index.len())
        .into_par_iter()
        .filter(|&i| {
            let e = index.ev(i);
            !e.is_dir && f.cheap_pass(&e) && !(o.skip_deps && is_dep_path(e.full))
        })
        .collect();
    let candidates = cands.len();
    let scanned_capped = o.max_files > 0 && candidates > o.max_files;
    if scanned_capped {
        cands.truncate(o.max_files);
    }
    // Adopt the resumed state only if it describes this exact candidate list.
    let mut state = match resume {
        Some(s) if s.idx_len == index.len() && candidates > 0
            && !s.first_path.is_empty()
            && s.first_path == index.ev(cands[0]).full
            && s.last_path == index.ev(cands[candidates - 1]).full
            && s.files_only == o.files_only => s,
        _ => GrepResume {
            bits: vec![0u64; candidates.div_ceil(64)],
            files: Vec::new(), lines: Vec::new(), files_only: o.files_only,
            idx_len: index.len(),
            first_path: if candidates > 0 { index.ev(cands[0]).full.to_string() } else { String::new() },
            last_path: if candidates > 0 { index.ev(cands[candidates - 1]).full.to_string() } else { String::new() },
        },
    };
    if state.bits.len() < candidates.div_ceil(64) {
        state.bits.resize(candidates.div_ceil(64), 0);
    }
    let deadline = Instant::now() + o.budget;
    let timed = std::sync::atomic::AtomicBool::new(false);

    let per: Vec<(bool, Vec<GrepHit>)> = {
        let bits = &state.bits;
        let scan = |(pos, &i): (usize, &usize)| -> (bool, Vec<GrepHit>) {
            if bits[pos >> 6] & (1u64 << (pos & 63)) != 0 {
                return (true, Vec::new()); // already read on an earlier call
            }
            if Instant::now() >= deadline {
                timed.store(true, std::sync::atomic::Ordering::Relaxed);
                return (false, Vec::new());
            }
            let e = index.ev(i);
        if o.max_file_size > 0 {
            let (size, _) = eff_meta(&e);
            if size > o.max_file_size {
                return (false, Vec::new());
            }
        }
        let bytes = match read_capped(e.full, o.max_scan_bytes) {
            Some(b) => b,
            None => return (false, Vec::new()),
        };
        if is_binary(&bytes) {
            return (true, Vec::new());
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut hits = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                let mut l = line.trim().to_string();
                if l.chars().count() > 200 {
                    l = l.chars().take(200).collect::<String>() + "…";
                }
                hits.push(GrepHit { path: e.full.to_string(), line_no: i + 1, line: l });
                if o.files_only || hits.len() >= o.per_file_cap {
                    break;
                }
            }
        }
        (true, hits)
        };
        match rayon::ThreadPoolBuilder::new().num_threads(o.io_threads).build() {
            Ok(p) => p.install(|| cands.par_iter().enumerate().map(&scan).collect()),
            Err(_) => cands.par_iter().enumerate().map(&scan).collect(),
        }
    };

    // Record everything read (this call or earlier ones) in the bitmap.
    for (pos, (read, _)) in per.iter().enumerate() {
        if *read {
            state.bits[pos >> 6] |= 1u64 << (pos & 63);
        }
    }
    let mut files_scanned = 0usize;
    for b in &state.bits {
        files_scanned += b.count_ones() as usize;
    }

    // Merge hits: seeded with everything found on earlier (partial) calls,
    // extended with this call's. The done-bit above guarantees no file can
    // contribute twice.
    let mut line_hits: Vec<GrepHit> = std::mem::take(&mut state.lines);
    let mut file_hits: Vec<FileHit> = std::mem::take(&mut state.files);
    let mut dir_counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut seen_paths: FxHashMap<String, ()> = FxHashMap::default();
    if o.files_only {
        for fh in &file_hits {
            *dir_counts.entry(parent(&fh.path).to_string()).or_insert(0) += 1;
        }
    } else {
        for h in &line_hits {
            if seen_paths.insert(h.path.clone(), ()).is_some() {
                continue;
            }
            *dir_counts.entry(parent(&h.path).to_string()).or_insert(0) += 1;
        }
    }
    for (_read, hits) in per {
        if hits.is_empty() {
            continue;
        }
        if o.files_only {
            let h = &hits[0];
            *dir_counts.entry(parent(&h.path).to_string()).or_insert(0) += 1;
            file_hits.push(FileHit { path: h.path.clone(), line_no: h.line_no, line: h.line.clone() });
        } else {
            for h in hits {
                if seen_paths.insert(h.path.clone(), ()).is_some() {
                    line_hits.push(h);
                } else {
                    *dir_counts.entry(parent(&h.path).to_string()).or_insert(0) += 1;
                    line_hits.push(h);
                }
            }
        }
    }
    let files_matched = if o.files_only { file_hits.len() } else { seen_paths.len() };
    let mut by_dir: Vec<(String, usize)> = dir_counts.into_iter().collect();
    by_dir.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let timed_out = timed.load(std::sync::atomic::Ordering::Relaxed);
    let complete = !timed_out && !scanned_capped;
    // Keep the un-truncated merged lists for the next resume call; the reply
    // payload below may be capped by `limit` and must not shrink the state.
    if !complete {
        state.files = file_hits.clone();
        state.lines = line_hits.clone();
    }
    let (total, truncated, data) = if o.files_only {
        let truncated = o.limit > 0 && file_hits.len() > o.limit;
        if truncated {
            file_hits.truncate(o.limit);
        }
        (files_matched, truncated, GrepData::Files(file_hits))
    } else {
        let total = line_hits.len();
        let truncated = o.limit > 0 && total > o.limit;
        if truncated {
            line_hits.truncate(o.limit);
        }
        (total, truncated, GrepData::Lines(line_hits))
    };

    let res = GrepResult {
        pattern: re.as_str().to_string(),
        candidates, files_scanned, files_matched, total, truncated,
        scanned_capped, timed_out, complete, group_by_dir: o.group_by_dir, deps_skipped: o.skip_deps, narrowed: o.narrowed, by_dir, data,
    };
    (res, state)
}

fn grep_json(r: &GrepResult) -> Value {
    let mut out = Map::new();
    out.insert("pattern".into(), json!(r.pattern));
    out.insert("candidates".into(), json!(r.candidates));
    out.insert("files_scanned".into(), json!(r.files_scanned));
    out.insert("files_matched".into(), json!(r.files_matched));
    out.insert("total".into(), json!(r.total));
    out.insert("truncated".into(), json!(r.truncated));
    out.insert("scanned_capped".into(), json!(r.scanned_capped));
    out.insert("timed_out".into(), json!(r.timed_out));
    out.insert("complete".into(), json!(r.complete));
    out.insert("deps_skipped".into(), json!(r.deps_skipped));
    if r.candidates > 0 {
        out.insert("progress_pct".into(), json!((r.files_scanned * 100 / r.candidates).min(100)));
    }
    out.insert("note".into(), json!(match (r.complete, r.deps_skipped) {
        (false, _) => if r.narrowed {
            "partial: time budget hit, but progress IS SAVED server-side. The payload below covers only what was scanned so far - do NOT treat it as the full answer and do NOT aggregate it yourself. Call grep again with the IDENTICAL arguments: the scan resumes where it stopped, hits accumulate server-side, and the finishing call returns the complete merged result (complete:true)."
        } else {
            "partial: time budget hit, progress IS SAVED server-side. CAUSE: this scan has NO ext/root filter, so it is reading every text file on the machine - that is why it is slow. Pick ONE: (a) if you truly need whole-machine coverage, re-call with the IDENTICAL arguments to resume until complete:true; (b) otherwise deliberately RESTART the query with ext (e.g. [\"py\"]) for a fast one-shot answer - restarting discards this partial, which is fine. Do not flip between the two, and never aggregate partial payloads yourself."
        },
        (true, true) => "complete over first-party code; dependency/library trees (site-packages, node_modules, .venv, ...) were skipped - pass include_deps:true to scan them too",
        (true, false) => "",
    }));
    // Server-side rollups so no caller ever has to re-open the results
    // artifact or re-aggregate with shell scripts. `roots` groups the folder
    // counts by coarse area (first 5 path components: e.g.
    // C:\Users\me\Documents\project), `top` is the biggest folders first.
    if !r.by_dir.is_empty() {
        let area_of = |dir: &str| -> String {
            let norm = dir.replace('/', "\\");
            let parts: Vec<&str> = norm.split('\\').filter(|p| !p.is_empty()).collect();
            let n = parts.len().min(if parts[0].len() == 2 && parts[0].ends_with(':') { 5 } else { 4 });
            parts[..n].iter().cloned().collect::<Vec<_>>().join("\\")
        };
        let mut roots: FxHashMap<String, usize> = FxHashMap::default();
        for (d, c) in &r.by_dir {
            *roots.entry(area_of(d)).or_insert(0) += c;
        }
        let mut roots: Vec<(String, usize)> = roots.into_iter().collect();
        roots.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.insert("roots".into(), json!(roots.iter()
            .map(|(d, c)| json!({"area": d, "files": c})).collect::<Vec<_>>()));
        let mut top: Vec<&(String, usize)> = r.by_dir.iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.insert("top".into(), json!(top.iter().take(15)
            .map(|(d, c)| json!({"dir": d, "count": c})).collect::<Vec<_>>()));
    }
    if r.files_matched > 40 || r.truncated {
        out.insert("advice".into(), json!(format!(
            "large result: {} files across {} folders. `roots` (per-area rollup), `top` (biggest folders), and `by_dir` above are already computed - answer grouping/summary questions from them directly. Do NOT re-read the output artifact or re-aggregate with shell (Group-Object/jq) - that duplicates work the server already did.",
            r.files_matched, r.by_dir.len())));
    }
    match &r.data {
        GrepData::Files(files) => {
            if r.group_by_dir {
                use std::collections::BTreeMap;
                let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
                for fh in files {
                    groups.entry(parent(&fh.path)).or_default().push(leaf(&fh.path));
                }
                let by_dir: Vec<Value> = groups.into_iter()
                    .map(|(dir, names)| json!({"dir": dir, "count": names.len(), "files": names}))
                    .collect();
                out.insert("dirs".into(), json!(by_dir.len()));
                out.insert("count".into(), json!(files.len()));
                out.insert("by_dir".into(), json!(by_dir));
            } else {
                let results: Vec<Value> = files.iter().map(|fh| json!({
                    "path": fh.path, "dir": parent(&fh.path), "name": leaf(&fh.path),
                    "line_no": fh.line_no, "line": fh.line,
                })).collect();
                out.insert("count".into(), json!(results.len()));
                out.insert("dirs".into(), json!(r.by_dir.len()));
                out.insert("by_dir".into(), json!(r.by_dir.iter().map(|(d, c)| json!({"dir": d, "count": c})).collect::<Vec<_>>()));
                out.insert("results".into(), json!(results));
            }
        }
        GrepData::Lines(hits) => {
            let results: Vec<Value> = hits.iter().map(|h| json!({
                "path": h.path, "dir": parent(&h.path), "name": leaf(&h.path),
                "line_no": h.line_no, "line": h.line,
            })).collect();
            out.insert("count".into(), json!(results.len()));
            out.insert("dirs".into(), json!(r.by_dir.len()));
            out.insert("by_dir".into(), json!(r.by_dir.iter().map(|(d, c)| json!({"dir": d, "count": c})).collect::<Vec<_>>()));
            out.insert("results".into(), json!(results));
        }
    }
    Value::Object(out)
}

// ------------------------------ Index build ------------------------------
static GREP_MEM_CACHE: std::sync::OnceLock<std::sync::Mutex<FxHashMap<String, String>>> =
    std::sync::OnceLock::new();

fn grep_mem_cache() -> &'static std::sync::Mutex<FxHashMap<String, String>> {
    GREP_MEM_CACHE.get_or_init(|| std::sync::Mutex::new(FxHashMap::default()))
}

fn grep_cache_path(key: &str) -> String {
    let dir = env::var("TEMP").unwrap_or_else(|_| ".".into());
    let mut hash: u64 = 1469598103934665603;
    for b in key.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(1099511628211);
    }
    format!("{}\\omp_fastfind2_grep_{:016x}.json", dir, hash)
}

// Partial-scan state lives next to the result cache, under a distinct suffix,
// so a resumed call and a cached complete result can never collide.
fn grep_state_path(key: &str) -> String { grep_cache_path(&format!("{}|state", key)) }

fn state_to_json(s: &GrepResume) -> String {
    json!({
        "idx_len": s.idx_len, "first": s.first_path, "last": s.last_path,
        "files_only": s.files_only, "bits": s.bits,
        "files": s.files.iter().map(|h| json!({"path": h.path, "line_no": h.line_no, "line": h.line})).collect::<Vec<_>>(),
        "lines": s.lines.iter().map(|h| json!({"path": h.path, "line_no": h.line_no, "line": h.line})).collect::<Vec<_>>(),
    }).to_string()
}

fn state_from_json(s: &str, o: &GrepOpts) -> Option<GrepResume> {
    let v: Value = serde_json::from_str(s).ok()?;
    if v.get("files_only")?.as_bool()? != o.files_only { return None; }
    let hit = |h: &Value| -> Option<GrepHit> {
        Some(GrepHit {
            path: h.get("path")?.as_str()?.to_string(),
            line_no: h.get("line_no")?.as_u64()? as usize,
            line: h.get("line")?.as_str()?.to_string(),
        })
    };
    Some(GrepResume {
        bits: v.get("bits")?.as_array()?.iter().filter_map(|b| b.as_u64()).collect(),
        files: v.get("files")?.as_array()?.iter().filter_map(|h| hit(h).map(|g|
            FileHit { path: g.path, line_no: g.line_no, line: g.line })).collect(),
        lines: v.get("lines")?.as_array()?.iter().filter_map(|h| hit(h)).collect(),
        files_only: o.files_only,
        idx_len: v.get("idx_len")?.as_u64()? as usize,
        first_path: v.get("first")?.as_str()?.to_string(),
        last_path: v.get("last")?.as_str()?.to_string(),
    })
}

// Single home for the grep result lifecycle: instant return of a cached
// complete result, transparent resume of a saved partial scan (same args =>
// scan continues, hits accumulate), persistence of new partials, and caching
// of complete results.
fn grep_cached(idx: &Index, filter: &Filter, re: &Regex, o: &GrepOpts, cache_key: &str) -> Value {
    // 1. Complete-result caches: memory first, then disk.
    if let Some(v) = grep_mem_cache().lock().ok()
        .and_then(|m| m.get(cache_key).cloned())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    { return v; }
    let cpath = grep_cache_path(cache_key);
    if let Ok(cached) = std::fs::read_to_string(&cpath) {
        if let Ok(v) = serde_json::from_str::<Value>(&cached) {
            if let Ok(mut m) = grep_mem_cache().lock() { m.insert(cache_key.to_string(), cached); }
            return v;
        }
    }
    // 2. Resume a saved partial scan for these exact arguments, if any.
    let spath = grep_state_path(cache_key);
    let resume = std::fs::read_to_string(&spath).ok().and_then(|s| state_from_json(&s, o));
    // 3. Run (or continue) the scan; persist progress or the complete result.
    let (res, state) = run_grep(idx, filter, re, o, resume);
    let v = grep_json(&res);
    if res.complete {
        let _ = std::fs::remove_file(&spath);
        let s = v.to_string();
        if let Ok(mut m) = grep_mem_cache().lock() { m.insert(cache_key.to_string(), s.clone()); }
        let _ = std::fs::write(&cpath, s);
    } else {
        let _ = std::fs::write(&spath, state_to_json(&state));
    }
    v
}

fn cache_path(key: &str) -> String {
    let dir = env::var("TEMP").unwrap_or_else(|_| ".".into());
    let mut hash: u64 = 1469598103934665603;
    for b in key.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(1099511628211);
    }
    format!("{}\\omp_fastfind2_{:016x}.idx", dir, hash)
}

// The default ignore rules, available to the indexer: with --index-ignores the
// trees every query already discards are never put in RAM at all.
fn default_ignored(full: &str) -> bool {
    DEFAULT_IGNORES.iter().any(|ig| ci_contains(full, ig))
}

fn save_cache(path: &str, index: &Index) {
    let f = match std::fs::File::create(path) {
        Ok(f) => f,
        Err(_) => return,
    };
    let mut w = io::BufWriter::with_capacity(1 << 20, f);
    for i in 0..index.len() {
        let _ = w.write_all(if index.flags[i] & F_DIR != 0 { b"D" } else { b"F" });
        let _ = write!(w, "{}\t{}\t{}\n", index.size[i], index.mtime[i], index.full(i));
    }
    let _ = w.flush();
}

// Parse the line-oriented cache straight into the arena index, one reused line
// buffer at a time - the file and its contents are never resident twice.
fn load_cache(path: &str) -> Option<Index> {
    let f = std::fs::File::open(path).ok()?;
    let fsize = f.metadata().ok().map(|m| m.len() as usize).unwrap_or(0);
    // Each line is roughly "#<size>\t<mtime>\t<path>\n", with path text making up
    // ~88% of the bytes. Biasing the estimates slightly high avoids a reallocation
    // (which would double the arena's committed size) on a full-size index.
    let est = fsize / 130;
    let mut idx = Index::with_capacity(est, (fsize / 10 * 9).min(u32::MAX as usize));
    let mut r = io::BufReader::with_capacity(1 << 20, f);
    let mut line = String::new();
    loop {
        line.clear();
        match r.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if line.len() < 2 || !(line.as_bytes()[0] == b'D' || line.as_bytes()[0] == b'F') {
            continue;
        }
        let is_dir = line.as_bytes()[0] == b'D';
        let mut it = line[1..].splitn(3, '\t');
        let size: u64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let mtime: i64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let full = match it.next() {
            Some(p) => p.trim_end_matches(['\n', '\r']),
            None => continue,
        };
        idx.push(full, is_dir, size, mtime);
    }
    Some(idx)
}

fn get_index(backend: &str, roots: &[String], threads: usize, refresh: bool,
             log: bool, cap: usize, index_ignores: bool) -> Result<(Index, String, String), String> {
    // cap / index_ignores are part of the cache key: a capped or filtered index
    // must never be served to a run that asked for everything.
    let opts = format!("|cap={}|ig={}", cap, if index_ignores { 1 } else { 0 });
    let (chosen, key) = if backend == "mft" {
        ("mft".to_string(), format!("mft{}", opts))
    } else {
        let key = format!(
            "walk|{}{}",
            roots.iter().map(|r| normalize_root(r).to_lowercase()).collect::<Vec<_>>().join("|"),
            opts
        );
        ("walk".to_string(), key)
    };
    let cpath = cache_path(&key);
    if !refresh {
        if let Some(idx) = load_cache(&cpath) {
            if log {
                eprintln!("[{}] loaded {} entries from cache ({:.0} MB resident)",
                          chosen, idx.len(), idx.arena.len() as f64 / (1024.0 * 1024.0));
            }
            return Ok((idx, chosen, key));
        }
    }
    let t = Instant::now();
    let idx = if chosen == "mft" {
        let drives = ntfs_drives();
        if drives.is_empty() {
            return Err("no NTFS volumes for mft backend".into());
        }
        let mut all = Index::default();
        for d in &drives {
            match build_mft(d, cap, index_ignores) {
                Ok(v) => all.append(v),
                Err(ERROR_ACCESS_DENIED) => {
                    return Err(format!(
                        "access denied opening {} - mft backend requires Administrator", d))
                }
                Err(e) => return Err(format!("mft enumeration of {} failed (error {})", d, e)),
            }
        }
        all
    } else {
        build_index(build_walk(roots, threads, cap, index_ignores))
    };
    if log {
        eprintln!("[{}] built {} entries in {:.2}s ({:.0} MB of path text)",
                  chosen, idx.len(), t.elapsed().as_secs_f64(),
                  idx.arena.len() as f64 / (1024.0 * 1024.0));
    }
    if cap > 0 && idx.len() >= cap {
        eprintln!("[{}] index stopped at the {} entry cap (--max-entries / \
                   FASTFIND_MAX_ENTRIES); results are partial until it is raised", chosen, cap);
    }
    save_cache(&cpath, &idx);
    Ok((idx, chosen, key))
}

// -------------------------------- Serve ----------------------------------
// Each stdin line is a JSON request object (same fields as the MCP tool);
// one JSON result line is returned per request.
fn serve(index: &Index, backend: &str) {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    let _ = writeln!(w, "READY\t{}\t{}", backend, index.len());
    let _ = w.flush();
    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(w, "{}", json!({"error": format!("bad json: {}", e)}));
                let _ = w.flush();
                continue;
            }
        };
        let is_grep = req.get("pattern").and_then(|p| p.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
        let out = match filter_from_value(&req) {
            Ok((filter, limit, offset)) => {
                if is_grep {
                    match grep_regex(&req) {
                        Ok((re, opts)) => grep_json(&run_grep(index, &filter, &re, &opts, None).0),
                        Err(e) => json!({"error": e}),
                    }
                } else {
                    result_json(backend, index, &run_query(index, &filter, limit, offset), offset)
                }
            }
            Err(e) => json!({"error": e}),
        };
        let _ = writeln!(w, "{}", out);
        let _ = w.flush();
    }
}

// -------------------------------- Main -----------------------------------
fn can_use_mft() -> bool {
    match ntfs_drives().first() {
        None => false,
        Some(d) => {
            let path = to_wide(&format!("\\\\.\\{}", d));
            let h = unsafe {
                CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_RW, std::ptr::null_mut(),
                            OPEN_EXISTING, 0, 0)
            };
            if h == INVALID_HANDLE_VALUE {
                false
            } else {
                unsafe { CloseHandle(h) };
                true
            }
        }
    }
}

fn default_threads() -> usize {
    let cores = thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    (cores * 4).clamp(4, 64)
}

// Index ceiling for the MCP server: 0 (the default) indexes everything. The MCP
// transport is started without argv, so both knobs are also readable from the
// environment, which is the only way to set them for the agent case.
fn max_entries_env() -> usize {
    env::var("FASTFIND_MAX_ENTRIES").ok().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn index_ignores_env() -> bool {
    matches!(env::var("FASTFIND_INDEX_IGNORES").ok().as_deref(), Some("1") | Some("true"))
}

fn build_default_index() -> Result<(Index, String, String), String> {
    let backend = if can_use_mft() { "mft" } else { "walk" };
    let roots = fixed_roots();
    get_index(backend, &roots, default_threads(), false, false,
              max_entries_env(), index_ignores_env())
}

// ------------------------------- MCP server ------------------------------
fn mcp_send(v: &Value) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(v.to_string().as_bytes());
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}

fn mcp_result(id: &Value, result: Value) {
    mcp_send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn mcp_error(id: &Value, code: i64, message: &str) {
    mcp_send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
}

fn mcp_tool_schema() -> Value {
    json!({
        "name": "search",
        "description": "Ultra-fast search over file and folder NAMES and PATHS across the whole machine (NTFS $MFT when elevated, else a parallel directory walk; index built once, kept in RAM). IMPORTANT - this tool does NOT read file contents: it cannot tell you what is inside a file. To answer 'every file that imports/uses/contains/calls X', 'which files mention X', or any request about text INSIDE files, use this server's sibling tool `grep` instead. If `grep` is not in your current tool list it still exists - the catalog may be truncated; discover it with your client's tool-search call (e.g. search namespace 'fastfind') before concluding content search is unavailable. Declare intent with structured filters instead of path regex. Built-in ignores (node_modules, .git, caches, TinyTeX, Steam, hashed cache filenames) are on by default. Returns structured JSON: per-hit {path,name,dir,ext,size,mtime,is_folder} plus a dirs:{path:count} rollup for grouping.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Optional name match. Substring by default; * ? wildcards; or a regex when regex=true. Omit to match everything (then filter with the fields below)."},
                "ext": {"type": "array", "items": {"type": "string"}, "description": "File extensions to include, e.g. [\"pdf\",\"docx\"] (no dot, no regex)."},
                "all_of": {"type": "array", "items": {"type": "string"}, "description": "AND terms: every term must appear in the full path (case-insensitive)."},
                "any_of": {"type": "array", "items": {"type": "string"}, "description": "OR terms: at least one must appear in the full path."},
                "none_of": {"type": "array", "items": {"type": "string"}, "description": "NOT terms: drop hits whose full path contains any of these."},
                "min_size": {"type": "integer", "description": "Minimum file size in bytes (drops tiny cache/font files)."},
                "max_size": {"type": "integer", "description": "Maximum file size in bytes."},
                "modified_after": {"type": "string", "description": "Only files modified on/after this date (YYYY-MM-DD or unix seconds)."},
                "exclude": {"type": "array", "items": {"type": "string"}, "description": "Extra path substrings to ignore, on top of the built-in ignore rules."},
                "no_default_ignores": {"type": "boolean", "description": "Disable built-in ignore rules (search caches/node_modules/etc too)."},
                "regex": {"type": "boolean", "description": "Treat query as a regular expression."},
                "match_path": {"type": "boolean", "description": "Match query against the full path instead of just the file name."},
                "root": {"type": "string", "description": "Scope results to files/folders under this directory."},
                "whole_word": {"type": "boolean", "description": "Match any_of/all_of/none_of terms only as whole tokens bounded by non-alphanumeric characters (so \"toc\" matches \\toc\\ but not CGMWTOCT)."},
                "max_results": {"type": "integer", "description": "Max results returned (default 100; 0 = all). Note: total/dirs always reflect the full match count."}
            }
        }
    })
}

fn grep_tool_schema() -> Value {
    json!({
        "name": "grep",
        "description": "Search file CONTENTS across the whole machine. ONE-SHOT RULE (apply first): pass ext (e.g. [\"py\"]) whenever the file type is known - without ext/root the call must read every text file on the machine and needs multiple budget-limited resume rounds. For 'files that import/use X' queries also ANCHOR the pattern, e.g. regex '^\\s*(import|from)\\s+numpy\\b' with ext [\"py\"] - an unanchored 'import numpy' also matches comments, docstrings, and type stubs and inflates the count. Use this tool - not `search`, which matches only names and paths - whenever the question is about text INSIDE files ('every file that imports numpy', 'which files call foo', 'where is this string'). WHICH MODE: if the request is 'grouped by folder', 'every file that...', 'which files import/use X', or otherwise expects many hits, pass group_by_dir:true -> one compact folder map, no post-processing. Use the default line mode only to see the actual matching lines of a few files. Every response carries a by_dir rollup - answer summary/grouping questions from by_dir, `roots`, and `top` directly, never by re-reading the output artifact or re-aggregating with shell; every response also carries server-computed `roots` (per-area rollup) and `top` (biggest folders). files_only:true = just the file list. Partials are resumable: re-call with IDENTICAL arguments; the server resumes and merges until complete:true.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Text to find inside files. Literal by default; set regex:true for a regular expression."},
                "root": {"type": "string", "description": "Scope to this directory. Only files under it are read."},
                "ext": {"type": "array", "items": {"type": "string"}, "description": "Restrict to these file extensions, e.g. [\"py\",\"ts\"]. THE main cost lever for grep: without ext every candidate file on the machine gets opened. Always pass it when the file type is known."},
                "all_of": {"type": "array", "items": {"type": "string"}, "description": "Only scan files whose full path contains all of these."},
                "any_of": {"type": "array", "items": {"type": "string"}, "description": "Only scan files whose full path contains at least one of these."},
                "none_of": {"type": "array", "items": {"type": "string"}, "description": "Skip files whose full path contains any of these."},
                "regex": {"type": "boolean", "description": "Treat pattern as a regular expression."},
                "ignore_case": {"type": "boolean", "description": "Case-insensitive match (default true)."},
                "whole_word": {"type": "boolean", "description": "Match the pattern only as a whole word."},
                "files_only": {"type": "boolean", "description": "Return one entry per matching file (path + first hit) instead of every line. Much smaller output."},
                "group_by_dir": {"type": "boolean", "description": "Return matches grouped by folder as by_dir:[{dir,count,files}]. Implies files_only. Use this for 'grouped by folder' in a single call. Every grep response also carries `roots` (coarse per-area rollup) and `top` (biggest folders) - answer summary questions from those, never by re-reading the output artifact or re-aggregating with shell."},
                "skip_deps": {"type": "boolean", "description": "Skip dependency/library trees - site-packages, node_modules, .venv, __pycache__, .git, *.egg-info/.dist-info, and the CPython stdlib (default true). Keeps a whole-machine scan fast and first-party."},
                "include_deps": {"type": "boolean", "description": "Also scan the dependency/library trees that skip_deps hides. Slower and mostly third-party code."},
                "max_scan_bytes": {"type": "integer", "description": "Read at most this many bytes per file (default 1048576; 0 = whole file). Matches past the cap are missed."},
                "io_threads": {"type": "integer", "description": "Parallel file readers (default 48). Higher helps on SSDs since scanning is I/O-bound."},
                "time_budget_secs": {"type": "integer", "description": "Internal per-call wall-clock ceiling, auto-capped to stay under the MCP transport timeout. Never set this. If a grep result comes back partial, simply re-call with the SAME arguments - the scan resumes server-side and accumulates until complete:true."},
                "max_files": {"type": "integer", "description": "Cap candidate files scanned (default 0 = unlimited)."},
                "per_file_cap": {"type": "integer", "description": "Max matching lines kept per file in line mode (default 50)."},
                "max_results": {"type": "integer", "description": "Cap returned rows (default 500 lines, or 5000 files in files_only/group_by_dir)."}
            },
            "required": ["pattern"]
        }
    })
}

fn mcp_serve() {
    eprintln!("[fastfind] MCP server up; building index in the background");
    // Build the whole-machine index off-thread so no tools/call blocks past the
    // client's transport timeout. Calls return a fast "still building" notice
    // until the index is ready.
    let (tx, rx) = std::sync::mpsc::channel::<Result<(Index, String, String), String>>();
    std::thread::spawn(move || {
        let _ = tx.send(build_default_index());
    });
    let started = Instant::now();
    let mut index: Option<(Index, String, String)> = None;
    let mut build_err: Option<String> = None;

    let stdin = io::stdin();
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if index.is_none() && build_err.is_none() {
            match rx.try_recv() {
                Ok(Ok(v)) => index = Some(v),
                Ok(Err(e)) => build_err = Some(e),
                Err(_) => {}
            }
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                mcp_error(&Value::Null, -32700, "parse error");
                continue;
            }
        };
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let id = match msg.get("id").cloned() {
            Some(v) if !v.is_null() => v,
            _ => continue,
        };
        match method {
            "initialize" => mcp_result(&id, json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fastfind", "version": "0.6.4"},
                "instructions": "fastfind exposes TWO tools and they are not interchangeable. `search` matches file and folder NAMES and PATHS only; it never reads file contents. `grep` searches file CONTENTS. If a request is about what is inside files - \"every file that imports numpy\", \"which files use/call/contain X\", \"where does this string appear\" - use `grep`, and pass group_by_dir:true when the answer should be grouped by folder. Dependency and library trees (site-packages, node_modules, .venv, __pycache__, .git, dist-info, CPython stdlib) are skipped by default; set include_deps:true only if third-party code is wanted. For grep, ALWAYS narrow with ext (e.g. [\"py\"]) when the file type is known - it is the difference between a one-call answer and a partial. If grep returns partial anyway, re-call with the IDENTICAL arguments: the server resumes and merges until complete:true - never change or split the query mid-resume. If a client shows only one tool from this server, the catalog is truncated rather than the tool missing - discover the other via the client's tool-search call."
            })),
            "ping" => mcp_result(&id, json!({})),
            "tools/list" => mcp_result(&id, json!({"tools": [mcp_tool_schema(), grep_tool_schema()]})),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                if name != "search" && name != "grep" {
                    mcp_error(&id, -32601, "unknown tool");
                    continue;
                }
                if let Some(e) = &build_err {
                    mcp_result(&id, json!({"content": [{"type": "text", "text": format!("error building index: {}", e)}], "isError": true}));
                    continue;
                }
                if index.is_none() {
                    let secs = started.elapsed().as_secs();
                    mcp_result(&id, json!({"content": [{"type": "text", "text": format!(
                        "fastfind is still building its in-RAM index ({}s elapsed). The whole-machine build runs once; retry this same call in a few seconds and it will return instantly.", secs)}],
                        "isError": false}));
                    continue;
                }
                let (filter, limit, offset) = match filter_from_value(&args) {
                    Ok(v) => v,
                    Err(e) => {
                        mcp_result(&id, json!({"content": [{"type": "text", "text": format!("error: {}", e)}], "isError": true}));
                        continue;
                    }
                };
                let (idx, label, idx_key) = index.as_ref().unwrap();
                let payload = if name == "grep" {
                    // Cache key = index identity + exact arguments: a repeat of
                    // the same call returns the stored complete result
                    // instantly, and a saved partial scan resumes where it
                    // stopped. Both are keyed on the serialized args, so any
                    // argument change starts (or finds) a different scan.
                    let args_str = serde_json::to_string(&args).unwrap_or_default();
                    // Version is part of the key: a response cached by an older
                    // build (different field layout/notes) must never be served
                    // after an upgrade.
                    let cache_key = format!("{}|v{}|{}", idx_key, env!("CARGO_PKG_VERSION"), args_str);
                    match grep_regex(&args) {
                        Ok((re, opts)) => grep_cached(idx, &filter, &re, &opts, &cache_key),
                        Err(e) => {
                            mcp_result(&id, json!({"content": [{"type": "text", "text": format!("error: {}", e)}], "isError": true}));
                            continue;
                        }
                    }
                } else {
                    let limit = if limit == 0 || limit > 500 { 500 } else { limit };
                    result_json(label, idx, &run_query(idx, &filter, limit, offset), offset)
                };
                mcp_result(&id, json!({
                    "content": [{"type": "text", "text": serde_json::to_string(&payload).unwrap()}],
                    "isError": false
                }));
            }
            _ => mcp_error(&id, -32601, "method not found"),
        }
    }
}

// ------------------------------- Installer -------------------------------
fn install(apply: bool, only: Option<&str>) {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "fastfind.exe".into());
    let home = env::var("USERPROFILE").unwrap_or_default();
    let appdata = env::var("APPDATA").unwrap_or_default();

    // The third field is the nesting path the entry is written under. Most agents
    // take a flat "mcpServers" key, but OpenCode V2 reads servers from
    // mcp.servers - a server placed directly under "mcp" is the deprecated form
    // and V2 does not read it.
    let targets: Vec<(&str, String, &[&str], Value, String)> = vec![
        ("omp", format!("{}\\.omp\\agent\\mcp.json", home), &["mcpServers"],
         json!({"type": "stdio", "command": exe.clone(), "args": ["--mcp"]}),
         format!("{}\\.omp", home)),
        ("claude-desktop", format!("{}\\Claude\\claude_desktop_config.json", appdata), &["mcpServers"],
         json!({"command": exe.clone(), "args": ["--mcp"]}),
         format!("{}\\Claude", appdata)),
        ("claude-code", format!("{}\\.claude.json", home), &["mcpServers"],
         json!({"command": exe.clone(), "args": ["--mcp"]}),
         format!("{}\\.claude.json", home)),
        ("opencode", format!("{}\\.config\\opencode\\opencode.json", home), &["mcp", "servers"],
         json!({"type": "local", "command": [exe.clone(), "--mcp"]}),
         format!("{}\\.config\\opencode", home)),
        ("cursor", format!("{}\\.cursor\\mcp.json", home), &["mcpServers"],
         json!({"command": exe.clone(), "args": ["--mcp"]}),
         format!("{}\\.cursor", home)),
    ];

    for (name, path, container, entry, marker) in &targets {
        if let Some(o) = only {
            if o != *name {
                continue;
            }
        }
        let file_exists = Path::new(path).exists();
        let present = only.is_some() || file_exists || Path::new(marker).exists();
        if !apply {
            println!("{:<15} {}  [config: {}, agent present: {}]", name, path, file_exists, present);
            println!("    under \"{}\": \"fastfind\": {}", container.join("."), entry);
            continue;
        }
        if !present {
            println!("{:<15} skipped (agent not detected; use --agent {} to force)", name, name);
            continue;
        }
        let mut root = if file_exists {
            let text = match std::fs::read_to_string(path) {
                Ok(s) => s,
                Err(e) => { println!("{:<15} SKIP: cannot read {} ({})", name, path, e); continue; }
            };
            match serde_json::from_str::<Value>(&text) {
                Ok(v) if v.is_object() => v,
                Ok(_) => { println!("{:<15} SKIP: {} is not a JSON object; not overwriting", name, path); continue; }
                Err(e) => { println!("{:<15} SKIP: {} not valid JSON ({}); not overwriting", name, path, e); continue; }
            }
        } else {
            json!({})
        };
        if file_exists {
            let _ = std::fs::copy(path, format!("{}.bak", path));
        }
        {
            // Walk down the container path, creating (or repairing) each level on
            // the way, then drop the entry in at the leaf.
            let (last, parents) = container.split_last().unwrap();
            let mut cur: &mut serde_json::Map<String, Value> = root.as_object_mut().unwrap();
            for key in parents {
                let next = cur.entry((*key).to_string()).or_insert_with(|| json!({}));
                if !next.is_object() {
                    *next = json!({});
                }
                cur = next.as_object_mut().unwrap();
            }
            let cont = cur.entry((*last).to_string()).or_insert_with(|| json!({}));
            if !cont.is_object() {
                *cont = json!({});
            }
            cont.as_object_mut().unwrap().insert("fastfind".to_string(), entry.clone());
        }
        if let Some(dir) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match std::fs::write(path, serde_json::to_string_pretty(&root).unwrap()) {
            Ok(_) => println!("{:<15} registered -> {}{}", name, path,
                              if file_exists { "  (backup: .bak)" } else { "  (created)" }),
            Err(e) => println!("{:<15} FAILED: {}", name, e),
        }
    }
    if !apply {
        println!("\n(dry run) add --apply to write, or --agent <name> to target one agent.");
    }
}

fn arg_val(argv: &[String], i: &mut usize) -> Option<String> {
    *i += 1;
    argv.get(*i).cloned()
}

fn main() {
    let argv: Vec<String> = env::args().skip(1).collect();

    if argv.first().map(|s| s.as_str()) == Some("install") {
        let apply = argv.iter().any(|a| a == "--apply");
        let only = argv.iter().position(|a| a == "--agent").and_then(|i| argv.get(i + 1)).cloned();
        install(apply, only.as_deref());
        return;
    }
    if argv.iter().any(|a| a == "--mcp") {
        mcp_serve();
        return;
    }

    let mut query: Option<String> = None;
    let mut roots: Vec<String> = Vec::new();
    let mut backend = "auto".to_string();
    let mut threads = 0usize;
    let mut refresh = false;
    let mut serve_mode = false;
    let mut json_out = false;
    let mut count = false;
    // Build-time memory knobs (env-first so the MCP entry point can set them too).
    let mut max_entries_arg = max_entries_env();
    let mut index_ignores_arg = index_ignores_env();
    // request fields
    let mut req = Map::new();
    let mut exts: Vec<Value> = Vec::new();
    let mut any_of: Vec<Value> = Vec::new();
    let mut all_of: Vec<Value> = Vec::new();
    let mut none_of: Vec<Value> = Vec::new();
    let mut exclude: Vec<Value> = Vec::new();
    let mut root_terms: Vec<Value> = Vec::new();

    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--root" => { if let Some(v) = arg_val(&argv, &mut i) { roots.push(v.clone()); root_terms.push(json!(v)); } }
            "--threads" => { if let Some(v) = arg_val(&argv, &mut i) { threads = v.parse().unwrap_or(0); } }
            "-n" | "--limit" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("max_results".into(), json!(v.parse::<u64>().unwrap_or(100))); } }
            "--offset" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("offset".into(), json!(v.parse::<u64>().unwrap_or(0))); } }
            "--ext" => { if let Some(v) = arg_val(&argv, &mut i) { for e in v.split(',') { exts.push(json!(e)); } } }
            "--any" => { if let Some(v) = arg_val(&argv, &mut i) { any_of.push(json!(v)); } }
            "--all" => { if let Some(v) = arg_val(&argv, &mut i) { all_of.push(json!(v)); } }
            "--none" => { if let Some(v) = arg_val(&argv, &mut i) { none_of.push(json!(v)); } }
            "--exclude" => { if let Some(v) = arg_val(&argv, &mut i) { exclude.push(json!(v)); } }
            "--min-size" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("min_size".into(), json!(v.parse::<u64>().unwrap_or(0))); } }
            "--max-size" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("max_size".into(), json!(v.parse::<u64>().unwrap_or(u64::MAX))); } }
            "--after" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("modified_after".into(), json!(v)); } }
            "-g" | "--grep" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("pattern".into(), json!(v)); } }
            "--max-file-size" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("max_file_size".into(), json!(v.parse::<u64>().unwrap_or(2_000_000))); } }
            "--no-ignore" => { req.insert("no_default_ignores".into(), json!(true)); }
            "-p" | "--path" => { req.insert("match_path".into(), json!(true)); }
            "-W" | "--whole-word" => { req.insert("whole_word".into(), json!(true)); }
            "-r" | "--regex" => { req.insert("regex".into(), json!(true)); }
            "-i" | "--case" => { req.insert("case".into(), json!(true)); }
            "--group-by-dir" => { req.insert("group_by_dir".into(), json!(true)); }
            "--files-only" => { req.insert("files_only".into(), json!(true)); }
            "--include-deps" => { req.insert("include_deps".into(), json!(true)); }
            "--io-threads" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("io_threads".into(), json!(v.parse::<u64>().unwrap_or(32))); } }
            "--time-budget" => { if let Some(v) = arg_val(&argv, &mut i) { req.insert("time_budget_secs".into(), json!(v.parse::<u64>().unwrap_or(22))); } }
            "--mft" => backend = "mft".into(),
            "--walk" => backend = "walk".into(),
            "--auto" => backend = "auto".into(),
            "--json" => json_out = true,
            "--count" => count = true,
            "--refresh" => refresh = true,
            "--serve" => serve_mode = true,
            "--max-entries" => { if let Some(v) = arg_val(&argv, &mut i) { max_entries_arg = v.parse().unwrap_or(0); } }
            "--index-ignores" => { index_ignores_arg = true; }
            other => { if query.is_none() { query = Some(other.to_string()); } }
        }
        i += 1;
    }
    if !exts.is_empty() { req.insert("ext".into(), Value::Array(exts)); }
    if !any_of.is_empty() { req.insert("any_of".into(), Value::Array(any_of)); }
    if !all_of.is_empty() { req.insert("all_of".into(), Value::Array(all_of)); }
    if !none_of.is_empty() { req.insert("none_of".into(), Value::Array(none_of)); }
    if !exclude.is_empty() { req.insert("exclude".into(), Value::Array(exclude)); }
    if !root_terms.is_empty() { req.insert("root".into(), Value::Array(root_terms)); }
    if let Some(q) = &query { req.insert("query".into(), json!(q)); }

    if threads == 0 {
        threads = default_threads();
    }
    if backend == "auto" {
        backend = if can_use_mft() { "mft".into() } else { "walk".into() };
    }
    if backend == "walk" && roots.is_empty() {
        roots = fixed_roots();
    }

    let (index, chosen, _) = match get_index(&backend, &roots, threads, refresh, true,
                                          max_entries_arg, index_ignores_arg) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };

    if serve_mode {
        serve(&index, &chosen);
        return;
    }

    let req = Value::Object(req);
    let (filter, limit, offset) = match filter_from_value(&req) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(2);
        }
    };
    // content grep mode when a --grep pattern was given
    if req.get("pattern").and_then(|p| p.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
        let (re, opts) = match grep_regex(&req) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("error: {}", e);
                std::process::exit(2);
            }
        };
        let g = run_grep(&index, &filter, &re, &opts, None).0;
        if count {
            println!("{}", g.total);
        } else if json_out {
            println!("{}", serde_json::to_string_pretty(&grep_json(&g)).unwrap());
        } else {
            let stdout = io::stdout();
            let mut w = io::BufWriter::new(stdout.lock());
            match &g.data {
                GrepData::Lines(hits) => {
                    for h in hits {
                        let _ = writeln!(w, "{}:{}: {}", h.path, h.line_no, h.line);
                    }
                }
                GrepData::Files(files) => {
                    if g.group_by_dir {
                        use std::collections::BTreeMap;
                        let mut groups: BTreeMap<&str, usize> = BTreeMap::new();
                        for fh in files { *groups.entry(parent(&fh.path)).or_default() += 1; }
                        for (dir, n) in groups {
                            let _ = writeln!(w, "{}  ({})", dir, n);
                        }
                    } else {
                        for fh in files {
                            let _ = writeln!(w, "{}", fh.path);
                        }
                    }
                }
            }
            let _ = w.flush();
            eprintln!("[grep] {} files matched ({} scanned / {} candidates){}",
                      g.files_matched, g.files_scanned, g.candidates,
                      if g.complete { "" } else { " - PARTIAL: raise --time-budget/--io-threads or scope with --root" });
        }
        return;
    }

    let r = run_query(&index, &filter, limit, offset);

    if count {
        println!("{}", r.total);
    } else if json_out {
        println!("{}", serde_json::to_string_pretty(&result_json(&chosen, &index, &r, offset)).unwrap());
    } else {
        let stdout = io::stdout();
        let mut w = io::BufWriter::new(stdout.lock());
        for &i in &r.hits {
            let _ = writeln!(w, "{}", index.full(i));
        }
        let _ = w.flush();
        eprintln!("[{}] {} shown / {} total ({} folders, {} files)",
                  chosen, r.hits.len(), r.total, r.folders, r.files);
    }
}
