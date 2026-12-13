// custom openai-compatible providers: any server that speaks the openai chat api (vllm, llama.cpp,
// a hosted one opencode has no entry for, a friend's box).
//
// opencode's http api can't add a provider, only its config files can. so cloverleaf keeps a config
// document of its own, ~/.config/cloverleaf/providers.json, and hands it to `opencode serve` at
// launch through OPENCODE_CONFIG (see server.rs). that's why adding or removing one restarts the
// server, and why the tui doesn't see them.
//
// this file is the one place cloverleaf stores an api key. a provider that only exists in config
// has no entry in opencode's key store, so the key has to sit next to it. the file is made 0600,
// and the key is only ever read back by opencode, never loaded into the ui.

use crate::ollama::{SHORT, agent, finish};
use serde_json::{Value, json};

pub const PACKAGE: &str = "@opencode/ai/providers/openai-compatible";

pub struct Custom {
    pub id: String,
    pub name: String,
    pub url: String,
    pub models: usize,
}

pub fn path() -> std::path::PathBuf {
    crate::app::state_path().with_file_name("providers.json")
}

fn read() -> Value {
    let doc: Value = std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
    if doc["providers"].is_object() { doc } else { json!({ "providers": {} }) }
}

fn write(doc: &Value) -> Result<(), String> {
    let p = path();
    // no providers left: no file, so the server isn't handed an empty document for nothing.
    if doc["providers"].as_object().is_none_or(|o| o.is_empty()) {
        return match std::fs::remove_file(&p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("{}: {e}", p.display())),
            _ => Ok(()),
        };
    }
    write_private(&p, &serde_json::to_string_pretty(doc).unwrap_or_default())
}

// write a file that may hold a key: 0600 from the moment it exists, and again in case it already
// existed with looser bits.
pub fn write_private(p: &std::path::Path, text: &str) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", p.display());
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(p).map_err(err)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(err)?;
        f.write_all(text.as_bytes()).map_err(err)
    }
    #[cfg(not(unix))]
    std::fs::write(p, text).map_err(err)
}

// add or replace one provider cloverleaf manages itself (llama.cpp). true = the file changed, so
// opencode needs a restart to see it.
pub fn set(id: &str, entry: Value) -> Result<bool, String> {
    let mut doc = read();
    if doc["providers"][id] == entry {
        return Ok(false);
    }
    doc["providers"][id] = entry;
    write(&doc).map(|_| true)
}

// what the settings window shows. deliberately leaves the keys on disk.
pub fn list() -> Vec<Custom> {
    let doc = read();
    let mut out: Vec<Custom> = doc["providers"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(id, v)| Custom {
                    id: id.clone(),
                    name: v["name"].as_str().unwrap_or(id).to_owned(),
                    url: v["settings"]["baseURL"].as_str().unwrap_or("").to_owned(),
                    models: v["models"].as_object().map(|m| m.len()).unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|c| c.name.to_lowercase());
    out
}

// "My vLLM box" -> "my-vllm-box": the provider id opencode knows it by.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_owned()
}

// one model as the server describes it. everything but the id is optional: the openai api has no
// field for context size, so each server invented its own (or none).
#[derive(Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub context: Option<u64>, // tokens
    pub vision: Option<bool>,
}

impl Found {
    fn bare(id: &str) -> Found {
        Found { id: id.to_owned(), context: None, vision: None }
    }
}

// `n_ctx` (llama.cpp: what it was started with) beats the training-time limit, which is only there
// for servers that don't say what they're actually running with.
fn parse_model(m: &Value) -> Option<Found> {
    let id = m.as_str().or(m["id"].as_str()).or(m["name"].as_str())?.to_owned();
    let context = [&m["meta"]["n_ctx"], &m["max_model_len"], &m["context_length"], &m["context_window"], &m["max_context_length"], &m["meta"]["n_ctx_train"]]
        .into_iter()
        .find_map(|v| v.as_u64().filter(|n| *n > 0));
    let inputs = m["architecture"]["input_modalities"].as_array();
    let vision = inputs.map(|a| a.iter().any(|x| x == "image"));
    Some(Found { id, context, vision })
}

// the standard "what models do you have" call: GET <base>/models -> { data: [{ id }, ...] }.
// a few servers answer with a bare array, or call the field `models`, or `name` instead of `id`.
pub fn fetch_models(url: &str, key: &str) -> Result<Vec<Found>, String> {
    let full = format!("{url}/models");
    let mut req = agent(SHORT).get(&full);
    if !key.is_empty() {
        req = req.header("Authorization", format!("Bearer {key}"));
    }
    let v: Value = serde_json::from_str(&finish(&full, req.call())?).map_err(|_| format!("{full} didn't answer with json. is that the right base url? it usually ends in /v1"))?;
    let items = [&v["data"], &v["models"], &v].into_iter().find_map(|x| x.as_array()).cloned().unwrap_or_default();
    let found: Vec<Found> = items.iter().filter_map(parse_model).collect();
    if found.is_empty() {
        return Err(format!("{full} listed no models. type them in the models field instead"));
    }
    Ok(found)
}

// llama.cpp names a model after its file path. show "Qwen4-35B-A3B", not "/home/x/models/….gguf".
pub fn pretty(id: &str) -> String {
    match id.strip_suffix(".gguf") {
        Some(stem) => stem.rsplit('/').next().unwrap_or(stem).to_owned(),
        None => id.to_owned(),
    }
}

// opencode assumes 200k of context and image input for a model it knows nothing about. both are
// usually wrong for a local server, and a too-big context means it never compacts in time.
pub fn model_json(m: &Found) -> Value {
    let mut out = json!({ "name": pretty(&m.id) });
    if let Some(ctx) = m.context {
        out["limit"] = json!({ "context": ctx, "output": (ctx / 4).clamp(1, 32_000) });
    }
    if let Some(vision) = m.vision {
        let input: &[&str] = if vision { &["text", "image"] } else { &["text"] };
        out["capabilities"] = json!({ "tools": true, "input": input, "output": ["text"] });
    }
    out
}

fn models_json(found: &[Found]) -> Value {
    Value::Object(found.iter().map(|m| (m.id.clone(), model_json(m))).collect())
}

// `models` is the optional hand-typed list ("a, b, c"); empty = ask the server.
// `taken` = provider ids opencode already has, which a custom one must not shadow.
pub fn add(name: &str, url: &str, key: &str, models: &str, taken: &[String]) -> Result<(), String> {
    let (name, key) = (name.trim(), key.trim());
    let url = url.trim().trim_end_matches('/');
    let id = slug(name);
    if id.is_empty() {
        return Err("it needs a name".to_owned());
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("the base url has to start with http:// or https://".to_owned());
    }
    let mut doc = read();
    if taken.contains(&id) || doc["providers"].get(&id).is_some() {
        return Err(format!("there's already a provider called `{id}`. pick another name"));
    }
    let typed: Vec<String> = models.split(',').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect();
    let found = if typed.is_empty() { fetch_models(url, key)? } else { typed.iter().map(|id| Found::bare(id)).collect() };
    doc["providers"][&id] = json!({
        "name": name,
        "package": PACKAGE,
        "settings": { "baseURL": url, "apiKey": key },
        "models": models_json(&found),
    });
    write(&doc)
}

pub fn remove(id: &str) -> Result<(), String> {
    let mut doc = read();
    if let Some(o) = doc["providers"].as_object_mut() {
        o.remove(id);
    }
    write(&doc)
}

// ask the server for its model list again, with the key that's already on disk.
pub fn refresh(id: &str) -> Result<(), String> {
    let mut doc = read();
    let entry = &doc["providers"][id];
    let (url, key) = (entry["settings"]["baseURL"].as_str().unwrap_or("").to_owned(), entry["settings"]["apiKey"].as_str().unwrap_or("").to_owned());
    if url.is_empty() {
        return Err(format!("no provider called `{id}`"));
    }
    doc["providers"][id]["models"] = models_json(&fetch_models(&url, &key)?);
    write(&doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_metadata() {
        let llama = parse_model(&json!({ "id": "/m/a-b.gguf", "meta": { "n_ctx": 131072, "n_ctx_train": 1048576 }, "architecture": { "input_modalities": ["text"] } })).unwrap();
        assert_eq!(llama, Found { id: "/m/a-b.gguf".into(), context: Some(131072), vision: Some(false) });
        let j = model_json(&llama);
        assert_eq!(j["name"], "a-b");
        assert_eq!(j["limit"], json!({ "context": 131072, "output": 32000 }));
        assert_eq!(j["capabilities"]["input"], json!(["text"]));
        assert_eq!(parse_model(&json!({ "id": "x", "max_model_len": 8192 })).unwrap().context, Some(8192));
        // nothing known: say nothing, and let opencode use its defaults.
        assert_eq!(model_json(&Found::bare("gpt-x")), json!({ "name": "gpt-x" }));
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My vLLM box"), "my-vllm-box");
        assert_eq!(slug("  together.ai  "), "together-ai");
        assert_eq!(slug("--"), "");
    }

    // the whole file round trip against a real openai-style endpoint (ollama's), in a throwaway
    // config dir so your real providers.json is never touched. needs ollama running.
    #[test]
    #[ignore]
    fn add_refresh_remove_live() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("cloverleaf-test-{}", std::process::id()));
        unsafe { std::env::set_var("XDG_CONFIG_HOME", &dir) };
        let url = "http://127.0.0.1:11434/v1/";

        assert!(add("", url, "", "", &[]).is_err());
        assert!(add("Probe Box", "127.0.0.1:11434", "", "", &[]).is_err());
        assert!(add("Probe Box", url, "", "", &["probe-box".to_owned()]).is_err());
        assert!(add("Probe Box", "http://127.0.0.1:9/v1", "", "", &[]).is_err()); // nothing listens there
        assert!(!path().exists(), "a failed add must not write anything");

        add("Probe Box", url, "sk-test", "", &[]).unwrap();
        let l = list();
        assert_eq!((l.len(), l[0].id.as_str(), l[0].url.as_str()), (1, "probe-box", "http://127.0.0.1:11434/v1"));
        assert!(l[0].models > 0);
        assert_eq!(std::fs::metadata(path()).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(add("probe box", url, "", "", &[]).is_err(), "same id twice");

        add("Typed", url, "", "a, b ,,c", &[]).unwrap();
        assert_eq!(list().iter().find(|c| c.id == "typed").unwrap().models, 3);
        refresh("typed").unwrap();
        assert_eq!(list().iter().find(|c| c.id == "typed").unwrap().models, l[0].models);

        remove("typed").unwrap();
        remove("probe-box").unwrap();
        assert!(!path().exists(), "the file goes away with the last provider");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
