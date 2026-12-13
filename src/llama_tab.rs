// the "llama.cpp" settings tab: your gguf folder, starting and stopping llama-server, and handing
// whatever it's serving to opencode. the non-ui half is llama.rs.

use crate::api::Msg;
use crate::app::{Action, App};
use crate::llama::{self, Config, Gguf, PROVIDER, Proc, Running, Served, Status};
use crate::model::ModelRef;
use crate::ollama::{Hw, detect_hw, fit, fit_color, fit_text, gb, gib, kv, need};
use crate::settings::{SMsg, dot, field_box};
use crate::theme::mono;
use crate::ui::{note, section, setting, solid_button};
use egui::{Frame, Label, RichText, Sense, Sides, TextEdit, Ui};

pub enum LMsg {
    Models(Vec<Gguf>, Option<Hw>),
    Status(u16, Status, Vec<Proc>), // (port that was asked, answer, llama-servers on this machine)
}

#[derive(Default)]
pub struct LlamaState {
    cfg: Option<Config>,
    hw: Option<Hw>,
    models: Vec<Gguf>,
    scanned: bool,

    status: Option<Status>, // None = not asked yet
    procs: Vec<Proc>,
    polled: f64,
    polling: bool,

    child: Option<Running>, // the server we started. dropping it stops it
    announce: bool,         // hand it to opencode as soon as it's ready
    died: String,           // end of the log, if it quit on its own
    restart_pending: bool,  // opencode needs a restart, but a session is busy

    open: Option<String>, // model whose flags are being edited
    // edit buffers for the settings at the bottom
    f_bin: String,
    f_dir: String,
    f_port: String,
    f_key: String,
}

enum Op {
    Start(String),
    Stop,
    Register,
    Use(ModelRef),
    Adopt(u16, String, Option<(String, String)>), // (port, key, (model, flags))
    SaveFlags,
    SaveSettings,
    Rescan,
}

fn msg(m: LMsg) -> Msg {
    Msg::Settings(SMsg::Llama(m))
}

impl App {
    fn llama_cfg(&mut self) -> Config {
        let l = &mut self.st.ll;
        if l.cfg.is_none() {
            let c = Config::load();
            (l.f_bin, l.f_dir, l.f_port, l.f_key) = (c.bin.clone(), c.dir.clone(), c.port.to_string(), c.key.clone());
            l.cfg = Some(c);
        }
        l.cfg.clone().unwrap_or_else(Config::load)
    }

    // for the CLOVERLEAF_LLAMA_START=/path/model.gguf debug hook.
    pub fn llama_debug_start(&mut self, model: String) {
        self.llama_exec(Op::Start(model));
    }

    pub fn llama_load(&mut self) {
        let dir = self.llama_cfg().dir;
        let want_hw = self.st.ll.hw.is_none();
        self.spawn(move |_| {
            let hw = want_hw.then(detect_hw);
            msg(LMsg::Models(llama::scan(&dir), hw))
        });
        self.llama_poll();
    }

    fn llama_poll(&mut self) {
        let cfg = self.llama_cfg();
        self.st.ll.polled = self.now();
        if std::mem::replace(&mut self.st.ll.polling, true) {
            return; // the last question hasn't been answered yet
        }
        self.spawn(move |_| msg(LMsg::Status(cfg.port, llama::probe(&cfg.url(), &cfg.key), llama::running_procs())));
    }

    pub fn on_llama(&mut self, m: LMsg) {
        match m {
            LMsg::Models(list, hw) => {
                self.st.ll.models = list;
                self.st.ll.scanned = true;
                if hw.is_some() {
                    self.st.ll.hw = hw;
                }
            }
            LMsg::Status(port, status, procs) => {
                self.st.ll.polling = false;
                if self.llama_cfg().port != port {
                    return; // answered for a port we've since moved off
                }
                self.st.ll.procs = procs;
                let announce = self.st.ll.announce && matches!(status, Status::Ready(_));
                self.st.ll.status = Some(status);
                if announce {
                    self.st.ll.announce = false;
                    self.llama_register();
                }
            }
        }
    }

    // every frame, settings open or not: notice our server dying, wait for it to finish loading,
    // and apply a restart that had to wait.
    pub fn llama_tick(&mut self) {
        if let Some(run) = &mut self.st.ll.child
            && let Ok(Some(status)) = run.child.try_wait()
        {
            self.st.ll.died = format!("llama-server quit ({status})\n{}", llama::log_tail(6));
            self.st.ll.child = None;
            self.st.ll.announce = false;
            self.st.ll.status = None;
            if !self.settings_open {
                self.error("llama-server quit. settings > llama.cpp has the log".to_owned());
            }
        }
        if self.st.ll.child.is_some() {
            if self.st.ll.announce && self.now() - self.st.ll.polled > 1.0 {
                self.llama_poll();
            }
            // nothing else wakes the ui while the model loads or if the server dies.
            self.ctx.request_repaint_after(std::time::Duration::from_secs(if self.st.ll.announce { 1 } else { 5 }));
        }
        if self.st.ll.restart_pending && self.ready && self.busy.is_empty() {
            self.st.ll.restart_pending = false;
            self.restart_server();
        }
    }

    // put the served model in the providers file, and restart opencode if that changed anything.
    fn llama_register(&mut self) {
        let cfg = self.llama_cfg();
        let Some(Status::Ready(served)) = &self.st.ll.status else { return };
        match crate::custom::set(PROVIDER, llama::provider_json(&cfg, &served.model)) {
            Ok(true) => {
                self.st.reload_customs();
                self.st.ll.restart_pending = true; // llama_tick does it once nothing is running
            }
            Ok(false) => {}
            Err(e) => self.error(e),
        }
    }

    fn llama_exec(&mut self, op: Op) {
        let mut cfg = self.llama_cfg();
        match op {
            Op::Start(model) => {
                self.st.ll.child = None; // stops the old one and frees the port
                self.st.ll.died.clear();
                match llama::start(&cfg, &model) {
                    Ok(run) => {
                        self.st.ll.child = Some(run);
                        self.st.ll.announce = true;
                        self.st.ll.status = Some(Status::Loading);
                        self.st.ll.polled = self.now();
                    }
                    Err(e) => self.st.ll.died = e,
                }
            }
            Op::Stop => {
                self.st.ll.child = None;
                self.st.ll.announce = false;
                self.st.ll.status = None;
                self.llama_poll();
            }
            Op::Register => self.llama_register(),
            Op::Use(m) => self.run(Action::SetModel(m)),
            Op::Adopt(port, key, flags) => {
                cfg.port = port;
                cfg.key = key;
                if let Some((model, flags)) = flags {
                    cfg.flags.insert(model, flags);
                }
                (self.st.ll.f_port, self.st.ll.f_key) = (cfg.port.to_string(), cfg.key.clone());
                self.llama_apply(cfg);
            }
            Op::SaveFlags => {
                if let Err(e) = cfg.save() {
                    self.error(e);
                }
            }
            Op::SaveSettings => {
                let Ok(port) = self.st.ll.f_port.trim().parse::<u16>() else {
                    return self.error("the port has to be a number from 1 to 65535".to_owned());
                };
                cfg.port = port.max(1);
                cfg.bin = self.st.ll.f_bin.trim().to_owned();
                cfg.dir = self.st.ll.f_dir.trim().to_owned();
                cfg.key = self.st.ll.f_key.trim().to_owned();
                self.llama_apply(cfg);
            }
            Op::Rescan => self.llama_load(),
        }
    }

    fn llama_apply(&mut self, cfg: Config) {
        if let Err(e) = cfg.save() {
            self.error(e);
        }
        self.st.ll.cfg = Some(cfg);
        self.st.ll.status = None;
        self.st.ll.polling = false;
        self.llama_load();
    }

    pub fn tab_llama(&mut self, ui: &mut Ui) {
        let p = self.pal;
        let cfg = self.llama_cfg();
        if self.now() - self.st.ll.polled > 2.0 {
            self.llama_poll();
        }
        ui.ctx().request_repaint_after_secs(1.0);

        let mut ops: Vec<Op> = Vec::new();
        let ready = self.ready;
        let opencode_models: Vec<ModelRef> = self.models.iter().map(|m| ModelRef { id: m.id.clone(), provider: m.provider.clone(), variant: None }).collect();
        let current = self.current_model();
        let l = &mut self.st.ll;
        let hw = l.hw.clone().unwrap_or_default();
        let ours = l.child.as_ref().map(|r| r.model.clone());

        // ---- what's on the port
        section(ui, &p, "Server");
        let served: Option<&Served> = match &l.status {
            Some(Status::Ready(s)) => Some(s),
            _ => None,
        };
        let (col, text) = match &l.status {
            None => (p.faint, "checking…".to_owned()),
            Some(Status::Down) if ours.is_some() => (p.accent, "starting…".to_owned()),
            Some(Status::Down) => (p.faint, format!("nothing running on port {}", cfg.port)),
            Some(Status::Loading) => (p.accent, "loading the model…".to_owned()),
            Some(Status::Denied) => (p.err, format!("something on port {} wants an api key. set it below", cfg.port)),
            Some(Status::Other(e)) => (p.err, e.clone()),
            Some(Status::Ready(s)) => {
                let ctx = s.model.context.map(|c| format!(" · {} context", tokens(c))).unwrap_or_default();
                (p.good, format!("{} on :{}{ctx}", crate::custom::pretty(&s.model.id), cfg.port))
            }
        };
        Sides::new().height(30.0).shrink_left().truncate().show(
            ui,
            |ui| {
                dot(ui, col);
                ui.label(RichText::new(text).size(13.5).color(p.text));
            },
            |ui| {
                if ours.is_some() && solid_button(ui, &p, "Stop", false).clicked() {
                    ops.push(Op::Stop);
                }
                let Some(s) = served else { return };
                let id = &s.model.id;
                let mine = opencode_models.iter().find(|m| m.provider == PROVIDER && &m.id == id);
                match mine {
                    Some(m) if ready => {
                        let using = current.as_ref().is_some_and(|c| c.provider == PROVIDER && c.id == *id);
                        if !using && solid_button(ui, &p, "Use it", true).on_hover_text("switch the chat to this model").clicked() {
                            ops.push(Op::Use(m.clone()));
                        }
                    }
                    Some(_) => {}
                    None => {
                        if ready && solid_button(ui, &p, "Add to opencode", false).clicked() {
                            ops.push(Op::Register);
                        }
                    }
                }
            },
        );
        if served.is_some() && ours.is_none() {
            note(ui, &p, "started outside cloverleaf, so it's yours to stop.");
        }
        if l.restart_pending {
            note(ui, &p, "opencode picks the model up after a restart. it'll do that as soon as no session is running.");
        }
        if !l.died.is_empty() {
            ui.add(Label::new(RichText::new(&l.died).font(mono(11.5)).color(p.err)).wrap());
        }
        // servers running elsewhere on this machine that we aren't looking at
        let our_pid = l.child.as_ref().map(|r| r.child.id());
        for pr in &l.procs {
            let (Some(port), Some(model)) = (pr.port(), pr.model()) else { continue };
            let flags = pr.extra_flags();
            if Some(pr.pid) == our_pid || (port == cfg.port && pr.key() == cfg.key && cfg.flags.get(model) == Some(&flags)) {
                continue;
            }
            Sides::new().height(28.0).shrink_left().truncate().show(
                ui,
                |ui| ui.label(RichText::new(format!("found {} on :{port} (pid {})", crate::custom::pretty(model), pr.pid)).size(12.5).color(p.dim)),
                |ui| {
                    if solid_button(ui, &p, "Use its settings", false).on_hover_text("watch this port, and remember its flags and key for next time").clicked() {
                        ops.push(Op::Adopt(port, pr.key().to_owned(), Some((model.to_owned(), flags.clone()))));
                    }
                },
            );
        }

        // ---- the folder
        section(ui, &p, "Models");
        for (name, bytes) in &hw.gpus {
            kv(ui, &p, name, &format!("{} vram", gib(*bytes)));
        }
        if l.models.is_empty() {
            let text = if l.scanned { format!("no .gguf files under {}", cfg.dir) } else { "looking…".to_owned() };
            note(ui, &p, &text);
        }
        let external = matches!(l.status, Some(ref s) if !matches!(s, Status::Down)) && ours.is_none();
        for m in &l.models {
            let running = ours.as_deref() == Some(&m.path) || served.is_some_and(|s| s.path == m.path);
            let f = fit(m.size, &hw);
            let open = l.open.as_deref() == Some(&m.path);
            let (mut name_clicked, mut flags_clicked) = (false, false);
            Sides::new().height(30.0).shrink_left().truncate().show(
                ui,
                |ui| {
                    dot(ui, if running { p.accent } else { p.faint });
                    let tip = format!("{}\n{} {}\ntrained for {} context", m.path, m.header.name, m.header.size_label, m.header.context.map(tokens).unwrap_or_else(|| "?".to_owned()));
                    name_clicked = ui.add(Label::new(RichText::new(&m.file).font(mono(13.0)).color(p.text)).sense(Sense::click())).on_hover_text(tip).clicked();
                    ui.label(RichText::new(gb(m.size)).size(12.5).color(p.dim));
                    ui.label(RichText::new(&m.header.arch).size(12.0).color(p.faint));
                },
                |ui| {
                    let label = if ours.as_deref() == Some(&m.path) { "Restart" } else if ours.is_some() { "Switch" } else { "Start" };
                    ui.add_enabled_ui(!external, |ui| {
                        if solid_button(ui, &p, label, false).on_disabled_hover_text("stop the server that's already on the port first, or pick another port").clicked() {
                            ops.push(Op::Start(m.path.clone()));
                        }
                    });
                    flags_clicked = solid_button(ui, &p, "Flags", open).clicked();
                    if l.hw.is_some() {
                        ui.label(RichText::new(fit_text(f, &hw)).size(12.5).color(fit_color(f, &p))).on_hover_text(format!("wants about {}", gib(need(m.size))));
                    }
                },
            );
            if name_clicked || flags_clicked {
                l.open = if open { None } else { Some(m.path.clone()) };
            }
            if open && let Some(c) = &mut l.cfg {
                let text = c.flags.entry(m.path.clone()).or_default();
                let resp = field_box(ui, &p, |ui| {
                    let hint = "extra llama-server flags, like -c 32768 -ngl 99. empty = let it fit itself to your gpu";
                    ui.add(TextEdit::multiline(text).desired_rows(1).font(mono(12.5)).frame(Frame::NONE).desired_width(f32::INFINITY).hint_text(RichText::new(hint).color(p.faint)))
                });
                if resp.lost_focus() {
                    ops.push(Op::SaveFlags);
                }
            }
        }

        // ---- downloads. borrows the whole app, so hand it copies and re-borrow after.
        let have: Vec<String> = l.models.iter().map(|m| m.file.clone()).collect();
        self.hf_section(ui, &cfg.dir, &hw, &have);
        let l = &mut self.st.ll;

        // ---- settings
        section(ui, &p, "Settings");
        let mut enter = false;
        for (label, value, secret) in [("llama-server", &mut l.f_bin, false), ("Model folder", &mut l.f_dir, false), ("Port", &mut l.f_port, false), ("API key", &mut l.f_key, true)] {
            setting(ui, &p, label, |ui| {
                field_box(ui, &p, |ui| {
                    let r = ui.add(TextEdit::singleline(value).password(secret).font(mono(12.5)).frame(Frame::NONE).desired_width(340.0));
                    enter |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                });
            });
        }
        let changed = l.f_bin.trim() != cfg.bin || l.f_dir.trim() != cfg.dir || l.f_port.trim() != cfg.port.to_string() || l.f_key.trim() != cfg.key;
        ui.horizontal(|ui| {
            ui.add_enabled_ui(changed, |ui| {
                if solid_button(ui, &p, "Save", changed).clicked() || (enter && changed) {
                    ops.push(Op::SaveSettings);
                }
            });
            if solid_button(ui, &p, "Rescan folder", false).clicked() {
                ops.push(Op::Rescan);
            }
        });
        note(ui, &p, &format!("a server started here stops when cloverleaf closes. its output goes to {}", llama::log_path().display()));

        for op in ops {
            self.llama_exec(op);
        }
    }
}

// 131072 -> "131k"
fn tokens(n: u64) -> String {
    if n >= 1000 { format!("{}k", n / 1000) } else { n.to_string() }
}
