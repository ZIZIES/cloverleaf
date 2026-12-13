// downloading gguf models from hugging face into the model folder, part of the llama.cpp tab.
// plain anonymous GETs: search, list a repo's files, fetch. nothing is sent until you search.
// a download goes to <name>.part and is renamed once it's whole, so a cancelled or dropped one
// picks up where it stopped.

use crate::api::{Msg, enc};
use crate::app::App;
use crate::llama::split_part;
use crate::ollama::{Hw, SHORT, agent, finish, fit, gb, size_chip};
use crate::settings::{SMsg, field_box};
use crate::theme::mono;
use crate::ui::{note, section, solid_button};
use egui::{Frame, RichText, Sense, Sides, TextEdit, Ui, vec2};
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const HUB: &str = "https://huggingface.co";

pub struct Repo {
    id: String, // "unsloth/Qwen3-8B-GGUF"
    downloads: u64,
}

// one downloadable model in a repo: a single file, or all the parts of a split one.
#[derive(Clone)]
pub struct Quant {
    pub label: String,             // "Q4_K_M"
    pub name: String,              // file name without extension and part numbers
    pub files: Vec<(String, u64)>, // (path in the repo, bytes), parts in order
}

impl Quant {
    fn size(&self) -> u64 {
        self.files.iter().map(|f| f.1).sum()
    }
}

pub enum HMsg {
    Search(Result<Vec<Repo>, String>),
    Files(String, Result<Vec<Quant>, String>),
    Progress(String, u64),                    // (name, bytes on disk so far)
    Done(String, Result<(), String>),
}

struct Download {
    name: String,
    repo: String,
    quant: Quant,
    done: u64,
    error: String, // non-empty = stopped, waiting for retry or dismiss
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct HfState {
    query: String,
    searching: bool,
    repos: Option<Vec<Repo>>,
    open: Option<String>, // repo whose files are shown
    files: Vec<Quant>,    // ... those files
    listing: bool,
    error: String,
    downloads: Vec<Download>,
}

enum Op {
    Search,
    Open(String),
    Start(String, Quant),
    Cancel(String),
    Dismiss(String),
}

fn msg(m: HMsg) -> Msg {
    Msg::Settings(SMsg::Hf(m))
}

// ---------------------------------------------------------------- the hub

fn get_json(url: &str) -> Result<Value, String> {
    let text = finish("hugging face", agent(SHORT).get(url).call())?;
    serde_json::from_str(&text).map_err(|e| format!("hugging face: {e}"))
}

fn search(query: &str) -> Result<Vec<Repo>, String> {
    let v = get_json(&format!("{HUB}/api/models?filter=gguf&sort=downloads&limit=8&search={}", enc(query)))?;
    Ok(v.as_array().into_iter().flatten().filter_map(|r| Some(Repo { id: r["id"].as_str()?.to_owned(), downloads: r["downloads"].as_u64().unwrap_or(0) })).collect())
}

// "Qwen3-8B-UD-Q4_K_M" -> "Q4_K_M". no recognisable quant: the whole name.
fn quant_label(name: &str) -> String {
    let is_quant = |t: &str| {
        let t = t.to_ascii_uppercase();
        let digit_after = |p: &str| t.strip_prefix(p).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
        ["Q", "IQ", "TQ", "F", "BF"].iter().any(|p| digit_after(p))
    };
    name.rsplit(['-', '.']).find(|t| is_quant(t)).unwrap_or(name).to_owned()
}

// a repo's file list -> the things you'd actually download. vision projectors and importance
// matrices are left out, split models become one entry.
fn group(tree: &Value) -> Vec<Quant> {
    let mut out: Vec<Quant> = Vec::new();
    let mut files: Vec<(&str, u64)> = tree
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| f["type"] == "file")
        .filter_map(|f| Some((f["path"].as_str()?, f["size"].as_u64()?)))
        .collect();
    files.sort();
    for (path, size) in files {
        let base = path.rsplit('/').next().unwrap_or(path);
        let Some(stem) = base.strip_suffix(".gguf") else { continue };
        // mtp-*: draft heads for speculative decoding, not a model you can chat with.
        if stem.starts_with("mmproj") || stem.starts_with("mtp-") || stem.contains("imatrix") {
            continue;
        }
        let name = split_part(stem).map(|p| p.0).unwrap_or(stem);
        match out.iter_mut().find(|q| q.name == name) {
            Some(q) => q.files.push((path.to_owned(), size)),
            None => out.push(Quant { label: quant_label(name), name: name.to_owned(), files: vec![(path.to_owned(), size)] }),
        }
    }
    out.sort_by_key(|q| q.size());
    out
}

fn list_files(repo: &str) -> Result<Vec<Quant>, String> {
    let q = group(&get_json(&format!("{HUB}/api/models/{repo}/tree/main?recursive=true"))?);
    if q.is_empty() { Err("no gguf models in that repo".to_owned()) } else { Ok(q) }
}

// ---------------------------------------------------------------- downloading

// only ever the last path component: a repo doesn't get to choose where on disk things land.
fn dest(dir: &str, repo_path: &str) -> Option<PathBuf> {
    Some(Path::new(dir).join(Path::new(repo_path).file_name()?))
}

fn url_path(p: &str) -> String {
    p.split('/').map(enc).collect::<Vec<_>>().join("/")
}

// one file, resuming from <dest>.part. `progress` gets the bytes of this file on disk so far.
fn fetch(url: &str, dest: &Path, size: u64, cancel: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", dest.display());
    if let Ok(m) = std::fs::metadata(dest) {
        return if m.len() == size { Ok(()) } else { Err(format!("{} already exists and is a different file", dest.display())) };
    }
    let part = PathBuf::from(format!("{}.part", dest.display()));
    let mut have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if have > size {
        have = 0; // the file upstream changed
    }
    if have < size {
        // no overall timeout: these are tens of gigabytes.
        let mut req = agent(None).get(url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let res = req.call().map_err(|e| format!("download: {e}"))?;
        let status = res.status().as_u16();
        if status >= 400 {
            return Err(format!("download: http {status}"));
        }
        if status != 206 {
            have = 0; // the server ignored the range and is sending it all
        }
        let mut file = std::fs::OpenOptions::new().write(true).create(true).append(have > 0).truncate(have == 0).open(&part).map_err(err)?;
        let mut body = res.into_body().into_reader();
        let mut buf = vec![0u8; 256 << 10];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_owned());
            }
            let n = body.read(&mut buf).map_err(|e| format!("download: {e}"))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(err)?;
            have += n as u64;
            progress(have);
        }
    }
    if have != size {
        return Err("the connection dropped before the file was complete".to_owned());
    }
    std::fs::rename(&part, dest).map_err(err)
}

fn download(dir: &str, repo: &str, q: &Quant, cancel: &AtomicBool, progress: &mut dyn FnMut(u64)) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    let mut before = 0;
    for (path, size) in &q.files {
        let to = dest(dir, path).ok_or_else(|| format!("bad file name in the repo: {path}"))?;
        fetch(&format!("{HUB}/{repo}/resolve/main/{}", url_path(path)), &to, *size, cancel, &mut |n| progress(before + n))?;
        before += size;
    }
    Ok(())
}

// ---------------------------------------------------------------- state + drawing

impl App {
    pub fn on_hf(&mut self, m: HMsg) {
        let h = &mut self.st.hf;
        match m {
            HMsg::Search(r) => {
                h.searching = false;
                match r {
                    Ok(list) => h.repos = Some(list),
                    Err(e) => h.error = e,
                }
            }
            HMsg::Files(repo, r) => {
                if h.open.as_deref() != Some(&repo) {
                    return;
                }
                h.listing = false;
                match r {
                    Ok(f) => h.files = f,
                    Err(e) => h.error = e,
                }
            }
            HMsg::Progress(name, done) => {
                if let Some(d) = h.downloads.iter_mut().find(|d| d.name == name) {
                    d.done = done;
                }
            }
            HMsg::Done(name, Ok(())) => {
                h.downloads.retain(|d| d.name != name);
                self.llama_load(); // it's in the folder now
            }
            HMsg::Done(name, Err(e)) => {
                if e == "cancelled" {
                    h.downloads.retain(|d| d.name != name);
                } else if let Some(d) = h.downloads.iter_mut().find(|d| d.name == name) {
                    d.error = e;
                }
            }
        }
    }

    fn hf_start(&mut self, dir: &str, repo: String, quant: Quant) {
        let name = quant.name.clone();
        if self.st.hf.downloads.iter().any(|d| d.name == name) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.st.hf.downloads.push(Download { name: name.clone(), repo: repo.clone(), quant: quant.clone(), done: 0, error: String::new(), cancel: cancel.clone() });
        let (tx, ctx) = self.channel();
        let dir = dir.to_owned();
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let res = download(&dir, &repo, &quant, &cancel, &mut |n| {
                if last.elapsed() > Duration::from_millis(150) {
                    last = Instant::now();
                    let _ = tx.send(msg(HMsg::Progress(name.clone(), n)));
                    ctx.request_repaint();
                }
            });
            let _ = tx.send(msg(HMsg::Done(name, res)));
            ctx.request_repaint();
        });
    }

    // `have` = names of the models already in the folder.
    pub fn hf_section(&mut self, ui: &mut Ui, dir: &str, hw: &Hw, have: &[String]) {
        let p = self.pal;
        let h = &mut self.st.hf;
        let mut ops: Vec<Op> = Vec::new();

        section(ui, &p, "Download from Hugging Face");
        for d in &h.downloads {
            let failed = !d.error.is_empty();
            let total = d.quant.size();
            Sides::new().height(28.0).shrink_left().truncate().show(
                ui,
                |ui| {
                    ui.label(RichText::new(&d.name).font(mono(13.0)).color(p.text));
                    let text = if failed { d.error.clone() } else { format!("{} / {} · {}%", gb(d.done), gb(total), (d.done * 100).checked_div(total).unwrap_or(0)) };
                    ui.label(RichText::new(text).size(12.5).color(if failed { p.err } else { p.dim }));
                },
                |ui| {
                    if failed {
                        if solid_button(ui, &p, "Dismiss", false).clicked() {
                            ops.push(Op::Dismiss(d.name.clone()));
                        }
                        if solid_button(ui, &p, "Retry", false).on_hover_text("picks up where it stopped").clicked() {
                            ops.push(Op::Dismiss(d.name.clone()));
                            ops.push(Op::Start(d.repo.clone(), d.quant.clone()));
                        }
                    } else if solid_button(ui, &p, "Cancel", false).on_hover_text("what's downloaded so far is kept, downloading again resumes").clicked() {
                        ops.push(Op::Cancel(d.name.clone()));
                    }
                },
            );
            let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
            ui.painter().rect_filled(bar, 2, p.raised);
            if total > 0 {
                let mut fill = bar;
                fill.set_width(bar.width() * (d.done as f32 / total as f32).clamp(0.0, 1.0));
                ui.painter().rect_filled(fill, 2, if failed { p.err } else { p.accent });
            }
        }

        let resp = field_box(ui, &p, |ui| ui.add(TextEdit::singleline(&mut h.query).frame(Frame::NONE).desired_width(f32::INFINITY).hint_text(RichText::new("search gguf models, then press enter").color(p.faint))));
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && !h.query.trim().is_empty() {
            ops.push(Op::Search);
        }
        if h.searching {
            note(ui, &p, "searching…");
        }
        if !h.error.is_empty() {
            note(ui, &p, &h.error);
        }
        if h.repos.as_ref().is_some_and(|r| r.is_empty()) {
            note(ui, &p, "nothing found.");
        }
        for r in h.repos.iter().flatten() {
            let open = h.open.as_deref() == Some(&r.id);
            Sides::new().height(28.0).shrink_left().truncate().show(
                ui,
                |ui| {
                    ui.label(RichText::new(&r.id).font(mono(13.0)).color(p.text));
                    ui.label(RichText::new(format!("{} downloads", count(r.downloads))).size(12.0).color(p.faint));
                },
                |ui| {
                    if solid_button(ui, &p, "Files", open).clicked() {
                        ops.push(Op::Open(r.id.clone()));
                    }
                },
            );
            if !open {
                continue;
            }
            if h.listing {
                note(ui, &p, "listing files…");
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
                for q in &h.files {
                    let size = q.size();
                    let taken = have.contains(&q.name) || h.downloads.iter().any(|d| d.name == q.name);
                    let resp = size_chip(ui, &p, &q.label, Some((size, true)), Some(fit(size, hw)), hw, taken, false);
                    let tip = if taken { format!("{} is already here or on its way", q.name) } else { format!("download {}", q.name) };
                    if resp.on_hover_text(tip).clicked() && !taken {
                        ops.push(Op::Start(r.id.clone(), q.clone()));
                    }
                }
            });
        }

        for op in ops {
            match op {
                Op::Search => {
                    let q = self.st.hf.query.trim().to_owned();
                    self.st.hf.searching = true;
                    self.st.hf.error.clear();
                    self.st.hf.open = None;
                    self.spawn(move |_| msg(HMsg::Search(search(&q))));
                }
                Op::Open(repo) => {
                    let h = &mut self.st.hf;
                    let same = h.open.as_deref() == Some(&repo);
                    h.open = (!same).then(|| repo.clone());
                    h.files.clear();
                    h.error.clear();
                    h.listing = !same;
                    if !same {
                        self.spawn(move |_| {
                            let r = list_files(&repo);
                            msg(HMsg::Files(repo, r))
                        });
                    }
                }
                Op::Start(repo, quant) => self.hf_start(dir, repo, quant),
                Op::Cancel(name) => {
                    if let Some(d) = self.st.hf.downloads.iter().find(|d| d.name == name) {
                        d.cancel.store(true, Ordering::Relaxed);
                    }
                }
                Op::Dismiss(name) => self.st.hf.downloads.retain(|d| d.name != name),
            }
        }
    }
}

// 9375239 -> "9.4M"
fn count(n: u64) -> String {
    match n {
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1_000.. => format!("{:.0}k", n as f64 / 1e3),
        _ => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn grouping() {
        let f = |p: &str, s: u64| json!({ "type": "file", "path": p, "size": s });
        let q = group(&json!([
            f("README.md", 1),
            f("mmproj-F16.gguf", 5),
            f("MTP/mtp-M-Q4_0.gguf", 3),
            f("M-Q4_K_M.gguf", 40),
            f("BF16/M-BF16-00002-of-00002.gguf", 50),
            f("BF16/M-BF16-00001-of-00002.gguf", 50),
        ]));
        assert_eq!(q.len(), 2);
        assert_eq!((q[0].label.as_str(), q[0].size()), ("Q4_K_M", 40));
        assert_eq!((q[1].label.as_str(), q[1].size(), q[1].files.len()), ("BF16", 100, 2));
        assert!(q[1].files[0].0.contains("00001"));
        assert_eq!(quant_label("stories260K"), "stories260K");
        assert_eq!(dest("/m", "../../etc/x.gguf"), Some(PathBuf::from("/m/x.gguf")));
    }

    // hits huggingface.co: searches, lists, downloads ~1 MB, then resumes it from half way.
    #[test]
    #[ignore]
    fn hub_live() {
        assert!(!search("qwen3").unwrap().is_empty());
        let repo = "ggml-org/models-moved";
        let q = list_files(repo).unwrap().into_iter().find(|q| q.name == "stories260K").expect("stories260K");
        let dir = std::env::temp_dir().join(format!("cloverleaf-hf-{}", std::process::id()));
        let dir_s = dir.to_string_lossy().into_owned();
        let cancel = AtomicBool::new(false);
        download(&dir_s, repo, &q, &cancel, &mut |_| {}).unwrap();
        let file = dest(&dir_s, &q.files[0].0).unwrap();
        let whole = std::fs::read(&file).unwrap();
        assert_eq!(whole.len() as u64, q.size());

        std::fs::remove_file(&file).unwrap();
        std::fs::write(format!("{}.part", file.display()), &whole[..whole.len() / 2]).unwrap();
        let mut first = None;
        download(&dir_s, repo, &q, &cancel, &mut |n| _ = first.get_or_insert(n)).unwrap();
        assert!(first.unwrap() > whole.len() as u64 / 2, "didn't resume");
        assert_eq!(std::fs::read(&file).unwrap(), whole);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
