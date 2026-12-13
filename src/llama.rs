// llama.cpp, without the ui: finding gguf files, reading their headers, running llama-server and
// asking a running one what it has loaded. the settings tab that drives this is llama_tab.rs.
//
// one server, on 127.0.0.1:<port>. whatever answers there is "the server", whether cloverleaf
// started it or you did from a terminal. (a llama-server on another machine is a custom provider.)

use crate::custom::Found;
use crate::ollama::{agent, finish};
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const PROVIDER: &str = "llama-cpp"; // the provider id opencode knows it by
pub const DEFAULT_PORT: u16 = 8090; // not 8080: everything and its dog listens there

// ---------------------------------------------------------------- settings

// ~/.config/cloverleaf/llama.json. 0600: it can hold the server's api key.
#[derive(Clone, PartialEq)]
pub struct Config {
    pub bin: String,  // llama-server: a path, or a name to look up on PATH
    pub dir: String,  // where the .gguf files are
    pub port: u16,
    pub key: String,  // api key of the server, empty = none
    pub flags: std::collections::BTreeMap<String, String>, // model path -> extra llama-server flags
}

fn home() -> String {
    std::env::var("HOME").unwrap_or_default()
}

// PATH first, then the two places a source build usually ends up.
fn find_bin() -> String {
    let on_path = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("llama-server").is_file()));
    if !on_path {
        for p in ["llama.cpp/build/bin/llama-server", ".local/bin/llama-server"] {
            let full = format!("{}/{p}", home());
            if Path::new(&full).is_file() {
                return full;
            }
        }
    }
    "llama-server".to_owned()
}

pub fn config_path() -> PathBuf {
    crate::app::state_path().with_file_name("llama.json")
}

impl Config {
    pub fn load() -> Config {
        let v: Value = std::fs::read_to_string(config_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        Config {
            bin: text("bin").unwrap_or_else(find_bin),
            dir: text("dir").unwrap_or_else(|| format!("{}/models", home())),
            port: v["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).unwrap_or(DEFAULT_PORT),
            key: text("key").unwrap_or_default(),
            flags: v["flags"].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()).unwrap_or_default(),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let v = json!({ "bin": self.bin, "dir": self.dir, "port": self.port, "key": self.key, "flags": self.flags });
        crate::custom::write_private(&config_path(), &serde_json::to_string_pretty(&v).unwrap_or_default())
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

// ---------------------------------------------------------------- gguf

#[derive(Default, Debug, PartialEq)]
pub struct Header {
    pub arch: String,          // "llama", "qwen3moe", ...
    pub name: String,          // general.name
    pub size_label: String,    // "8B", "35B-A3B"
    pub context: Option<u64>,  // what the model was trained for
    pub kind: String,          // "model" (or nothing), "mmproj", "adapter"
}

fn u32_le(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn u64_le(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

// gguf string: u64 length, then the bytes. the cap is so a junk file can't ask for exabytes.
fn string(r: &mut impl Read) -> io::Result<String> {
    let n = u64_le(r)?;
    if n > 1 << 16 {
        return Err(bad("string too long"));
    }
    let mut b = vec![0; n as usize];
    r.read_exact(&mut b)?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

// bytes taken by a fixed-size value type, None for strings and arrays.
fn width(ty: u32) -> Option<i64> {
    match ty {
        0 | 1 | 7 => Some(1),
        2 | 3 => Some(2),
        4..=6 => Some(4),
        10..=12 => Some(8),
        _ => None,
    }
}

fn skip<R: Read + Seek>(r: &mut BufReader<R>, ty: u32) -> io::Result<()> {
    if let Some(w) = width(ty) {
        return r.seek_relative(w);
    }
    match ty {
        8 => {
            let n = u64_le(r)?;
            r.seek_relative(i64::try_from(n).map_err(|_| bad("string too long"))?)
        }
        9 => {
            let (inner, n) = (u32_le(r)?, u64_le(r)?);
            match width(inner) {
                Some(w) => r.seek_relative(i64::try_from(n).ok().and_then(|n| n.checked_mul(w)).ok_or_else(|| bad("array too long"))?),
                None if inner == 8 => (0..n).try_for_each(|_| skip(r, 8)),
                None => Err(bad("nested array")),
            }
        }
        _ => Err(bad("unknown value type")),
    }
}

// header: "GGUF", u32 version, u64 tensor count, u64 key count, then the keys, each
// (string key, u32 type, value). everything we want comes before the tokenizer's huge arrays,
// so stop there instead of walking them.
pub fn parse_header<R: Read + Seek>(r: &mut BufReader<R>) -> io::Result<Header> {
    let mut magic = [0; 4];
    r.read_exact(&mut magic)?;
    if &magic != b"GGUF" {
        return Err(bad("not a gguf file"));
    }
    if u32_le(r)? < 2 {
        return Err(bad("gguf v1 is too old")); // v1 had 32-bit lengths
    }
    let _tensors = u64_le(r)?;
    let keys = u64_le(r)?;
    let mut h = Header::default();
    for _ in 0..keys.min(10_000) {
        let key = string(r)?;
        if key.starts_with("tokenizer.") {
            break;
        }
        let ty = u32_le(r)?;
        match (key.as_str(), ty) {
            ("general.architecture", 8) => h.arch = string(r)?,
            ("general.name", 8) => h.name = string(r)?,
            ("general.size_label", 8) => h.size_label = string(r)?,
            ("general.type", 8) => h.kind = string(r)?,
            (k, 4) if k.ends_with(".context_length") => h.context = Some(u32_le(r)? as u64),
            (k, 10) if k.ends_with(".context_length") => h.context = Some(u64_le(r)?),
            _ => skip(r, ty)?,
        }
    }
    Ok(h)
}

// ---------------------------------------------------------------- the model folder

pub struct Gguf {
    pub path: String, // what -m gets: the file, or the first part of a split one
    pub file: String, // file name without ".gguf" (and without the part numbers)
    pub size: u64,    // all parts
    pub header: Header,
}

// "model-00002-of-00005" -> ("model", 2)
pub fn split_part(stem: &str) -> Option<(&str, u32)> {
    let (rest, total) = stem.rsplit_once("-of-")?;
    let (name, n) = rest.rsplit_once('-')?;
    let digits = |s: &str| s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit());
    (digits(total) && digits(n)).then(|| n.parse().ok().map(|n| (name, n)))?
}

// every model under `dir`, a few folders deep. vocab-only files, vision projectors and loras are
// left out: they aren't something you can chat with.
pub fn scan(dir: &str) -> Vec<Gguf> {
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    let mut todo = vec![(PathBuf::from(dir), 0)];
    while let Some((d, depth)) = todo.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let path = e.path();
            let Ok(meta) = std::fs::metadata(&path) else { continue }; // follows symlinks
            if meta.is_dir() {
                if depth < 3 {
                    todo.push((path, depth + 1));
                }
            } else if path.extension().is_some_and(|x| x == "gguf") {
                files.push((path, meta.len()));
            }
        }
    }
    let mut out = Vec::new();
    for (path, len) in &files {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        let (name, size) = match split_part(stem) {
            Some((name, 1)) => {
                let same = |p: &PathBuf| p.parent() == path.parent() && p.file_stem().and_then(|s| s.to_str()).and_then(split_part).is_some_and(|x| x.0 == name);
                (name, files.iter().filter(|f| same(&f.0)).map(|f| f.1).sum())
            }
            Some(_) => continue, // counted with part 1
            None => (stem, *len),
        };
        let Ok(header) = File::open(path).and_then(|f| parse_header(&mut BufReader::new(f))) else { continue };
        if name.starts_with("mmproj") || name.starts_with("mtp-") || name.starts_with("ggml-vocab") || matches!(header.kind.as_str(), "mmproj" | "adapter") {
            continue;
        }
        out.push(Gguf { path: path.to_string_lossy().into_owned(), file: name.to_owned(), size, header });
    }
    out.sort_by_key(|m| m.file.to_lowercase());
    out
}

// ---------------------------------------------------------------- command lines

// the value of the last `--long v`, `-s v` or `--long=v`. llama-server lets later flags win too.
pub fn flag<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let mut found = None;
    for (i, a) in args.iter().enumerate() {
        if names.contains(&a.as_str()) {
            found = args.get(i + 1).map(String::as_str);
        } else if let Some((k, v)) = a.split_once('=')
            && names.contains(&k)
        {
            found = Some(v);
        }
    }
    found
}

const MODEL: &[&str] = &["-m", "--model"];
const PORT: &[&str] = &["--port"];
const KEY: &[&str] = &["--api-key"];

// a llama-server that's running on this machine, read out of /proc.
pub struct Proc {
    pub pid: u32,
    pub args: Vec<String>, // without argv[0]
}

impl Proc {
    pub fn model(&self) -> Option<&str> {
        flag(&self.args, MODEL)
    }
    // llama-server's own default changed between releases, so only report one that was spelled out.
    pub fn port(&self) -> Option<u16> {
        flag(&self.args, PORT)?.parse().ok()
    }
    pub fn key(&self) -> &str {
        flag(&self.args, KEY).unwrap_or("")
    }
    // everything except model, port and key, which cloverleaf keeps track of by itself.
    pub fn extra_flags(&self) -> String {
        let own = [MODEL, PORT, KEY].concat();
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.args.len() {
            let a = &self.args[i];
            if own.contains(&a.as_str()) {
                i += 2;
                continue;
            }
            if !a.split_once('=').is_some_and(|x| own.contains(&x.0)) {
                out.push(quote(a));
            }
            i += 1;
        }
        out.join(" ")
    }
}

// put quotes back around an argument that needs them to survive split_command.
fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '"', '\'']) {
        a.to_owned()
    } else if a.contains('\'') {
        format!("\"{a}\"")
    } else {
        format!("'{a}'")
    }
}

pub fn running_procs() -> Vec<Proc> {
    let mut out = Vec::new();
    for e in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else { continue };
        let mut args = raw.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned());
        if args.next().is_some_and(|exe| exe.rsplit('/').next() == Some("llama-server")) {
            out.push(Proc { pid, args: args.collect() });
        }
    }
    out
}

// ---------------------------------------------------------------- the server we start

pub fn log_path() -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| format!("{}/.local/state", home()));
    PathBuf::from(base).join("cloverleaf/llama-server.log")
}

pub struct Running {
    pub child: Child,
    pub model: String,
}

impl Drop for Running {
    fn drop(&mut self) {
        crate::server::stop(&mut self.child);
    }
}

// loopback only unless the model's own flags say otherwise: they go last, so they win.
pub fn command_args(cfg: &Config, model: &str) -> Vec<String> {
    let mut args: Vec<String> = ["--host", "127.0.0.1", "--port", &cfg.port.to_string(), "-m", model].map(str::to_owned).to_vec();
    args.extend(crate::settings::split_command(cfg.flags.get(model).map(String::as_str).unwrap_or("")));
    args
}

pub fn start(cfg: &Config, model: &str) -> Result<Running, String> {
    if std::net::TcpListener::bind(("127.0.0.1", cfg.port)).is_err() {
        return Err(format!("port {} is already taken. stop what's on it or pick another port", cfg.port));
    }
    let log = log_path();
    let open = || -> io::Result<(File, File)> {
        std::fs::create_dir_all(log.parent().unwrap_or(Path::new(".")))?;
        let f = File::create(&log)?;
        Ok((f.try_clone()?, f))
    };
    let (out, err) = open().map_err(|e| format!("{}: {e}", log.display()))?;
    let mut cmd = Command::new(&cfg.bin);
    cmd.args(command_args(cfg, model)).stdin(Stdio::null()).stdout(out).stderr(err);
    // the key goes through the environment so it isn't readable off the process list.
    if !cfg.key.is_empty() {
        cmd.env("LLAMA_API_KEY", &cfg.key);
    }
    let child = cmd.spawn().map_err(|e| format!("couldn't run `{}` ({e}). set the path to llama-server below", cfg.bin))?;
    Ok(Running { child, model: model.to_owned() })
}

// the last few lines of the log, for when it dies.
pub fn log_tail(lines: usize) -> String {
    let Ok(mut f) = File::open(log_path()) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let _ = f.seek(io::SeekFrom::Start(len.saturating_sub(16 << 10)));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

// ---------------------------------------------------------------- asking the server

#[derive(Debug)]
pub enum Status {
    Down,           // nothing answers
    Loading,        // up, still reading the model
    Denied,         // wants an api key we don't have
    Ready(Served),
    Other(String),  // something's on the port and it isn't a llama-server we understand
}

#[derive(Debug)]
pub struct Served {
    pub model: Found,       // context = what one request can actually use
    pub path: String,       // the gguf it has loaded
}

pub fn probe(url: &str, key: &str) -> Status {
    let http = agent(Some(Duration::from_secs(3)));
    let get = |path: &str| {
        let mut req = http.get(format!("{url}{path}"));
        if !key.is_empty() {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        req.call()
    };
    let Ok(health) = get("/health") else { return Status::Down };
    match health.status().as_u16() {
        503 => return Status::Loading,
        401 => return Status::Denied,
        200 => {}
        n => return Status::Other(format!("{url}/health answered http {n}")),
    }
    // /health is open even with a key set; /props isn't.
    let props = match get("/props") {
        Ok(r) if r.status().as_u16() == 401 => return Status::Denied,
        res => finish("props", res).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null),
    };
    let list = match crate::custom::fetch_models(&format!("{url}/v1"), key) {
        Ok(l) => l,
        Err(e) => return Status::Other(e),
    };
    let Some(mut model) = list.into_iter().next() else { return Status::Other("no model".to_owned()) };
    if let Some(n) = props["default_generation_settings"]["n_ctx"].as_u64().filter(|n| *n > 0) {
        model.context = Some(n);
    }
    if let Some(v) = props["modalities"]["vision"].as_bool() {
        model.vision = Some(v);
    }
    let path = props["model_path"].as_str().unwrap_or(&model.id).to_owned();
    Status::Ready(Served { model, path })
}

// the provider entry that lets opencode use it.
pub fn provider_json(cfg: &Config, m: &Found) -> Value {
    let mut model = crate::custom::model_json(m);
    let input: &[&str] = if m.vision == Some(true) { &["text", "image"] } else { &["text"] };
    model["capabilities"] = json!({ "tools": true, "input": input, "output": ["text"] });
    // where llama-server puts thinking, so opencode can send it back on the next turn.
    model["compatibility"] = json!({ "reasoningField": "reasoning_content" });
    json!({
        "name": "llama.cpp",
        "package": crate::custom::PACKAGE,
        "settings": { "baseURL": format!("{}/v1", cfg.url()), "apiKey": cfg.key },
        "models": { m.id.clone(): model },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn args(s: &str) -> Vec<String> {
        s.split(' ').map(str::to_owned).collect()
    }

    fn put_str(out: &mut Vec<u8>, s: &str) {
        out.extend((s.len() as u64).to_le_bytes());
        out.extend(s.as_bytes());
    }

    #[test]
    fn header() {
        let mut f = b"GGUF".to_vec();
        f.extend(3u32.to_le_bytes());
        f.extend(0u64.to_le_bytes());
        f.extend(5u64.to_le_bytes());
        put_str(&mut f, "general.architecture");
        f.extend(8u32.to_le_bytes());
        put_str(&mut f, "llama");
        put_str(&mut f, "general.tags"); // a string array, to be skipped
        f.extend(9u32.to_le_bytes());
        f.extend(8u32.to_le_bytes());
        f.extend(2u64.to_le_bytes());
        put_str(&mut f, "a");
        put_str(&mut f, "bb");
        put_str(&mut f, "llama.context_length");
        f.extend(4u32.to_le_bytes());
        f.extend(8192u32.to_le_bytes());
        put_str(&mut f, "general.name");
        f.extend(8u32.to_le_bytes());
        put_str(&mut f, "Tiny");
        put_str(&mut f, "tokenizer.ggml.tokens"); // never read past this
        let h = parse_header(&mut BufReader::new(Cursor::new(f))).unwrap();
        assert_eq!((h.arch.as_str(), h.name.as_str(), h.context), ("llama", "Tiny", Some(8192)));
        assert!(parse_header(&mut BufReader::new(Cursor::new(b"nope....".to_vec()))).is_err());
    }

    #[test]
    fn splits() {
        assert_eq!(split_part("big-Q4-00002-of-00005"), Some(("big-Q4", 2)));
        assert_eq!(split_part("state-of-the-art"), None);
        assert_eq!(split_part("plain"), None);
    }

    #[test]
    fn flags() {
        let p = Proc { pid: 1, args: args("-m /m/a.gguf -ngl 99 --port=8082 --api-key s3cret -ts 7,3 --jinja") };
        assert_eq!((p.model(), p.port(), p.key()), (Some("/m/a.gguf"), Some(8082), "s3cret"));
        assert_eq!(p.extra_flags(), "-ngl 99 -ts 7,3 --jinja");
        let spaced = Proc { pid: 1, args: vec!["--chat-template-kwargs".into(), r#"{"a": 1}"#.into()] };
        assert_eq!(crate::settings::split_command(&spaced.extra_flags()), spaced.args);
    }

    // looks at the real model folder and llama-server on this machine, changes nothing.
    #[test]
    #[ignore]
    fn scan_live() {
        let cfg = Config::load();
        for m in scan(&cfg.dir) {
            eprintln!("{} · {} · {} bytes · ctx {:?}", m.file, m.header.arch, m.size, m.header.context);
        }
        for p in running_procs() {
            eprintln!("pid {} port {:?}: {}", p.pid, p.port(), p.extra_flags());
        }
    }

    // starts a real llama-server on a spare port with CLOVERLEAF_TEST_GGUF (something tiny), cpu only.
    #[test]
    #[ignore]
    fn serve_live() {
        let Ok(model) = std::env::var("CLOVERLEAF_TEST_GGUF") else { return eprintln!("skipped: set CLOVERLEAF_TEST_GGUF to a small .gguf") };
        let mut cfg = Config::load();
        cfg.port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        cfg.key = "sk-test".to_owned();
        cfg.flags = [(model.clone(), "-ngl 0 --device none -c 2048".to_owned())].into();
        let run = start(&cfg, &model).unwrap();
        let mut status = Status::Down;
        for _ in 0..300 {
            status = probe(&cfg.url(), &cfg.key);
            if matches!(status, Status::Ready(_)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let Status::Ready(served) = status else { panic!("never came up: {status:?}\n{}", log_tail(20)) };
        assert!(matches!(probe(&cfg.url(), "wrong"), Status::Denied));
        assert_eq!(served.path, model);
        assert!(served.model.context.is_some());
        eprintln!("{}", provider_json(&cfg, &served.model));
        drop(run);
        assert!(matches!(probe(&cfg.url(), &cfg.key), Status::Down), "still up after drop");
    }
}
