<p align="center"><img src="assets/cloverleaf.svg" width="96" alt="cloverleaf logo"></p>

# cloverleaf

a native gui for [opencode](https://opencode.ai). the built in one is a website and half of it
doesn't work, so this is a real window instead: rust + [egui](https://github.com/emilk/egui),
no webview, no electron.

it doesn't reimplement opencode. it starts `opencode serve` in the background and talks to its
http api, so your sessions, config, keys and models are the same ones the tui uses.

status: early, but usable day to day. linux/wayland is what it's built and tested on.

## what works

- all your existing sessions in a sidebar, grouped by project, with a filter
- live streaming: text, thinking, and tool calls on a timeline rail. edits open a colored diff,
  everything else is a one-liner you click to expand
- markdown, tables, syntax highlighted code blocks
- permission prompts (allow once / always / reject) and the agent's multiple-choice questions
- model, agent and reasoning-effort pickers
- `/commands` (yours plus `/new` `/models` `/agents` `/sessions` `/compact` `/rename`), and `!cmd` to run shell
- command palette for everything
- settings: accent color, window opacity, ui scale, provider keys and browser logins, mcp servers,
  plugins, skills, saved permissions
- quick connect for claude and openai (api key, or your subscription login) and ollama cloud
- custom providers: add any server that speaks the openai api with a name, a url and a key
- tok/s next to the context meter
- ollama: download, remove and unload models, with each one marked as fitting in vram, needing
  vram + ram, or too big for your machine
- llama.cpp: start, stop and switch `llama-server` from the gguf files in a folder, with flags
  remembered per model. the running model is added to opencode with its real context size. servers
  you started yourself are picked up too, and can lend cloverleaf their port, key and flags
- download ggufs from hugging face, resumable, with each quant marked by whether it fits
- session rename (`/rename`, or right click in the sidebar)
- real window transparency, so compositor blur (hyprland etc) shows through the background while
  text stays solid

not there yet: `@file` mentions, image paste, undo/revert, session fork, subagent sessions,
an embedded terminal.

## build + run

you need:

- rust 1.95 or newer. get it from [rustup](https://rustup.rs), distro packages are usually too old
- **opencode 2** on your `PATH`: `curl -fsSL https://opencode.ai/v2/install | bash` or `npm i -g @opencode/cli`.
  the old `opencode-ai` npm package is 1.x, doesn't have the api cloverleaf talks to, and never updates to 2.
  if you keep both, cloverleaf uses `opencode2` when it's on your `PATH`
- linux. that's what it's built and tested on. macos might build, windows hasn't been tried

install it straight from git. it lands in `~/.cargo/bin`, which rustup puts on your `PATH`:

```sh
cargo install --locked --git https://github.com/ZIZIES/cloverleaf
cloverleaf            # uses the current directory as the project
cloverleaf ~/code/x   # or point it at one
```

run the same command with `--force` to update. `--locked` builds with the exact dependency versions in
`Cargo.lock`, which is what it's tested with.

or build it yourself:

```sh
git clone https://github.com/ZIZIES/cloverleaf
cd cloverleaf
cargo build --release
./target/release/cloverleaf
```

## keys

| key | does |
| --- | --- |
| `enter` / `shift+enter` | send / newline |
| `ctrl+k` | command palette |
| `ctrl+n` | new session |
| `ctrl+b` | toggle sidebar |
| `ctrl+,` | settings |
| `esc` | stop the running session |

## where things live

- `~/.config/cloverleaf/state.json`: cloverleaf's own settings (accent, opacity, scale, default
  model/agent, mcp servers you added from the settings window). nothing secret goes in here.
- `~/.config/cloverleaf/providers.json`: custom providers, only exists once you add one. this one
  does hold their api keys, see below.
- `~/.config/cloverleaf/llama.json`: llama.cpp tab settings (binary, model folder, port, flags,
  the server's api key if it has one). mode 0600.
- `~/.local/state/cloverleaf/llama-server.log`: output of the last llama-server cloverleaf started.
- everything else (sessions, api keys, providers, plugins) belongs to opencode and stays where
  opencode keeps it.

### about api keys

cloverleaf never stores your keys and never reads them back. a key you paste in settings is sent
once to the opencode server on your own machine, which stores it, and is wiped from the ui. the
providers tab only asks the server whether something is connected.

the one exception is a custom provider you add yourself. opencode's key store only holds keys for
providers it knows, so that key is kept by cloverleaf, in `~/.config/cloverleaf/providers.json`
(mode 0600), next to the provider's url and model list. the file is passed to the opencode server
at launch and never read back into the ui.

the other local one is your own `llama-server` key, if it has one: it is kept in `llama.json` and
`providers.json` (both 0600) and shown masked in the llama.cpp tab. "use its settings" reads it
off the running server's command line.

the server cloverleaf spawns listens on `127.0.0.1` on a random port with a random password made
fresh each launch, and is killed when the window closes.

### what it talks to

the opencode server on your machine, plus what the two local model tabs need:

- ollama tab: your ollama server, and plain anonymous requests to `ollama.com` (the list of
  models) and `registry.ollama.ai` (download sizes). nothing is sent until you open the tab.
- llama.cpp tab: your llama-server on `127.0.0.1`, and `huggingface.co` only once you search or
  download there.

custom providers are asked for their model list when you add or refresh one.

## env vars

| var | does |
| --- | --- |
| `CLOVERLEAF_SERVER` | attach to an already running `opencode serve` at this url instead of spawning one |
| `CLOVERLEAF_PASSWORD` | password for that server |
| `CLOVERLEAF_OPENCODE` | the opencode binary to run, if it isn't `opencode2` or `opencode` on your `PATH` |

there are also a few `CLOVERLEAF_SHOT` / `CLOVERLEAF_OPEN` / `CLOVERLEAF_PROMPT` hooks used for
scripted testing, see `debug_hooks` in `src/app.rs`.

## code map

about 7k lines, plain threads and channels, no async runtime. `cargo test` runs the offline tests,
`cargo test -- --ignored` also checks the ollama.com scraper, does a real (tiny) pull + delete, and
round-trips a custom provider against your local ollama. they also do a tiny hugging face download,
and start a real `llama-server` if `CLOVERLEAF_TEST_GGUF` points at a small model.

| file | what |
| --- | --- |
| `src/main.rs` | window setup |
| `src/server.rs` | spawns `opencode serve`, kills it on exit |
| `src/api.rs` | blocking http client + the server-sent-events reader thread |
| `src/model.rs` | structs parsed out of the api's json |
| `src/app.rs` | state, event handling, actions |
| `src/ui.rs` | drawing: sidebar, transcript, composer, palette |
| `src/settings.rs` | the settings window |
| `src/ollama.rs` | its ollama tab: talks to ollama, works out what fits |
| `src/llama.rs` | llama.cpp: gguf headers, running llama-server, asking it what it loaded |
| `src/llama_tab.rs`, `src/hf.rs` | the llama.cpp tab, and downloading from hugging face |
| `src/custom.rs` | custom openai-compatible providers and the file they live in |
| `src/theme.rs`, `src/logo.rs` | palette + fonts, the clover |

opencode's http api is marked experimental upstream. this was written against opencode 2.2.5, every
route and event it uses is still in 2.5.1's api spec, and it may need touching up when that api moves.

## credits

- palette is from [ampersand](https://github.com/ZIZIES/ampersand)
- fonts: [Inter](https://github.com/rsms/inter) and
  [JetBrains Mono](https://github.com/JetBrains/JetBrainsMono), both under the SIL Open Font
  License (texts in `assets/licenses/`)

## license

Apache-2.0, see [LICENSE](LICENSE).
