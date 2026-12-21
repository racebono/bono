# Bono

Bono is a desktop AI race engineer and spotter for sim racing across Le Mans Ultimate, RaceRoom Racing Experience, and iRacing. Ask questions by voice or text and get spoken answers grounded in live telemetry: fuel and energy range, tyre condition, lap times, weather, nearby cars, pit strategy, and race standings.

Built in Rust with SDL3 and egui, Bono uses local CPU speech recognition and Piper text-to-speech across 25 supported languages. NVIDIA's Parakeet v3 covers 22 European languages and Alibaba FunAudioLLM's SenseVoiceSmall covers English, Japanese, Chinese, and Korean—both run on the processor so they never steal GPU frames from the simulator. The engineer supports Bono Cloud, Claude, Ollama, and OpenAI-compatible APIs.

### Race engineer, strategy, and spotter

- **Voice pit stop setup (LMU & iRacing):** ask the engineer to check or change your next pit stop (fuel, tyres, repairs) and request or cancel a stop by voice or chat. Pit menu control is supported in Le Mans Ultimate and iRacing, and is not available in RaceRoom.
- **Local weather & race strategy engine (LMU):** in Le Mans Ultimate, Bono runs local weather and full-field race strategy models to evaluate pit timing, fuel and virtual energy targets, mixed or partial tyre stops, weekend tyre allocation, and multiclass traffic.
- **Proactive commentary & radio style:** in **Settings → Engineer**, turn on **Race commentary** for unprompted updates on the straights about your pace, rivals, tyres, and mistakes across practice, qualifying, and races, and pick between **Spicy** (calm and blunt) and **Neutral** (just the facts) radio styles.
- **Live Race Analyst & auto-prepared pit stops (Bono Cloud, LMU):** with an eligible Bono Cloud account, the background **Race analyst** follows Le Mans Ultimate races to keep strategy up to date, and **Prepare pit stops** can automatically apply its fuel, tyre, and repair calls to LMU's pit menu—keeping fuel-to-the-flag topped up each lap without touching settings you changed yourself or modifying the menu while you are in the pit lane.
- **Automatic spotter:** reads telemetry directly to call traffic, flags, car alerts, and weather changes. It keeps quiet in qualifying sessions unless **In qualifying** is turned on in its menu. With **Lap times in qualifying** on, it calls the time of each qualifying lap, even while otherwise quiet. It calls the start of a race, and its restart after a red flag, unless **Race starts** is turned off, and a car closing to within a second behind in a race, unless **Car behind** is turned off. It calls local yellow flags in the player's sector or the next one (on iRacing, which doesn't say which sectors are yellow, the yellow shown to the player), unless **Yellow flags** is turned off.
- **Compressed local recordings:** telemetry is stored locally in compressed `bono-vfs` SQLite recordings under `%LOCALAPPDATA%\bono\recordings\<sim>\` (`lmu`, `iracing`, `raceroom`), or a custom folder set via the **Recordings** window or `BONO_RECORDINGS_DIR`. Open the **Recordings** window from Settings to browse, move, or delete saved sessions.

## Simulator support

All current simulator integrations run on Windows:

- **Le Mans Ultimate:** a plugin records telemetry, scoring, and weather data. Bono can install, update, and enable its plugin from the setup guide or Simulators menu. Close the game before installing or updating it.
- **RaceRoom Racing Experience:** Bono reads the game's shared memory directly; no Bono plugin is required.
- **iRacing:** Bono reads the iRacing SDK's shared memory and session info directly; no Bono plugin is required. iRacing shares the player's car in detail but other cars only by lap progress, lap times, places, gear and revs, and it gives no world positions, so the spotter takes cars alongside from iRacing's own left/right report. Sector times, lap starts, opponents' speeds, pit stops and gaps are worked out from that lap progress.

Bono locates Le Mans Ultimate and RaceRoom in Steam's libraries; both games are assumed to be installed through Steam. It follows Steam's running flags and also checks running processes once a second (`Le Mans Ultimate.exe`; `RRRE64.exe` or `RRRE.exe`; `iRacingSim64DX11.exe`, `iRacingSim64.exe` or `iRacingSim.exe`), so games launched outside Steam are detected too. iRacing is followed by its process alone, wherever it's installed. On Windows, a fresh process-name snapshot every 30 polls catches games hidden by cached names after process-ID reuse, even while another game runs. Recording settings are passed to a game again each time it starts running.

The application contains Linux and macOS build paths, but its current simulator adapters are Windows-only.

## Getting started

Launch `bono.exe` from a packaged build, keeping its `assets/`, `phonemizer/`, and `plugins/` folders alongside it. To build your own copy, see [Building from source](#building-from-source).

The first-run setup guide walks through:

1. Choosing the interface language and the languages you speak, and downloading speech models.
2. Detecting your simulator and setting up its plugin, if needed.
3. Selecting a language-model provider and model.
4. Choosing and testing your microphone.
5. Choosing an output device and downloading a voice.
6. Binding a push-to-talk key or wheel button, plus an optional conversation-reset button.
7. Performing a radio check.

Reopen the guide from Settings at any time. Start your simulator, enter a session, and ask questions such as “How many laps of fuel do I have?” or “What was my last lap time?” You can also type in the chat. Voice recognition requires Parakeet v3 or SenseVoiceSmall; spoken replies require a Piper voice and the phonemizer helper.

## Updates

Packaged Windows builds update themselves from this repository's GitHub releases. A stable build follows stable releases; a nightly build follows nightlies. The **Update** menu shows the running version and whether a newer one is available. At launch, a newer version is offered in a popup.

Downloading and installing are separate steps. **Download** fetches the release's `bono-windows-x86_64.zip`, checks its size and SHA-256, and unpacks it into the installation's `update/` folder. The Update menu then shows a sign. **Install and restart** closes Bono, puts the new version in place and opens it again. Each file and folder at the top of the new version replaces the installation's by renaming, after moving the old one to `update/backup/`. If anything can't be replaced, everything moved goes back, the old version opens, and the Update menu says what went wrong. Other files in the installation folder stay, except legacy GPU runtime DLLs of older versions (CUDA, DirectML, Vulkan), which the new version removes. Settings, speech-to-text models and Piper voices live in the per-user preference directory, so every version keeps them. The installation folder must be writable, and only one running Bono per installation can update it. Installing needs Bono to be able to start an installer that outlives it, which some programs that launch others prevent; start Bono by itself then. Development builds don't update themselves.

A stable build is newer when its release tag (`v1.0.0` or `1.0.0`) is a higher version than the running app's Cargo version. Releasing therefore requires bumping `version` in `Cargo.toml` first, and the release workflow refuses tags that don't match it. A nightly is the most recently published `nightly-*` prerelease that has its zip, unless the running app's own nightly was published at the same time or later. A release whose zip is still uploading, or whose zip has no SHA-256 digest on GitHub, isn't offered.

## Language-model providers

Choose the provider and model in the Provider menu. The model must support tool calls so the engineer can query telemetry.

- **Bono Cloud:** available while signed in to an authorized Bono account, with no provider or model configuration required. Bono Cloud selects the engineer models and settings for you, displays your remaining driving allowance in Settings, and—on eligible plans in Le Mans Ultimate races—enables the background **Race analyst** and automatic pit stop preparation.
- **Claude** (the default): enter an API key in the app, or launch it with `ANTHROPIC_API_KEY` set. The client also accepts `ANTHROPIC_AUTH_TOKEN` when no API key is set, and an optional `ANTHROPIC_WORKSPACE_ID`.
- **Ollama:** run an Ollama server and pull a model before selecting it in Bono. The default address is `http://127.0.0.1:11434`; override it in the app or with `OLLAMA_HOST`.
- **OpenAI-compatible API:** use a server implementing chat completions and model listing. The default base URL is OpenAI's, `https://api.openai.com/v1`; for a local server such as llama.cpp, set it to e.g. `http://127.0.0.1:8080/v1`. Set the base URL in the app, including `/v1` where required, and enter an API key in the app or use `OPENAI_API_KEY` if authentication is required. This adapter supports local servers such as llama.cpp and LM Studio as well as hosted endpoints. For llama.cpp, enable tool calling with `--jinja`.

Environment variables must be available to the Bono process; the application does not automatically load a `.env` file. Credentials entered in the app are persisted in its JSON configuration.

Claude's **Prompt cache lifetime** setting defaults to `1h`; choose `5m` for shorter caching. The JSON setting is `model.claude.cache_ttl`. It applies to both the system prompt and conversation cache. One-hour cache writes cost more, but keep the cache available between questions more than five minutes apart.

Speech recognition and synthesis run locally. With a remote language-model endpoint, questions and telemetry returned by the engineer's tools are sent to that endpoint. Initial speech-model downloads require internet access.

In the **Engineer** menu, **Spoken language** fixes the language of replies using an installed voice; **Pilot's language** follows the input as before. **Heard language** independently fixes the pilot's input language, so you can speak one language and receive replies in another. Speech-to-text engine selection is automatic: Parakeet v3 is used for European languages (and English alone), and SenseVoiceSmall is used for Japanese, Chinese, Korean, or bilingual combinations among English/Japanese/Chinese/Korean. When installed voices cannot be auto-detected by a single engine (for example Spanish + Japanese), Bono warns inline and asks you to pick a **Heard language**. While the wanted engine isn't downloaded yet, the other engine listens if present, and the menu offers the download (and deletion of an unused engine). With **Automatic** input, speech language detection is skipped when only one voice language is installed; selecting an input language always skips detection. The spotter keeps its own language setting.

## Troubleshooting

### Speech recognition timing

Both Parakeet v3 and SenseVoiceSmall run on the CPU via ONNX Runtime, never on the GPU, so a busy simulator GPU does not slow transcription down or cost simulator frames. The log (`%APPDATA%\bono\bono\output.log` on Windows) records how long each transcription took.

## Account integration

The application's `account` module implements browser login, logout, account lookup, and session
restoration. Configure `BONO_ACCOUNT_ORIGIN` with the website origin at build time
(for example, `https://your-site.example`). When configured, app startup loads
the saved account and refreshes its session in the background. Without this setting,
account integration is disabled. HTTP origins are accepted only on loopback for development.

The account handle is available through `AppState::account()`. Clone it into a background
task and call `login().await` or `logout().await`. The topbar's **Account** menu opens
browser login, shows the signed-in user's name and email, and offers **Sign out**.
While login is pending, **Cancel** closes the local callback listener. Account operations
run in the background; progress and errors appear in the menu.
`login()` opens the system browser for website sign-in and explicit approval, then receives a browser
redirect on a temporary HTTP listener bound to `127.0.0.1`
on an OS-assigned port. The callback carries a single-use authorization code and random
state; the app exchanges the code over HTTPS using PKCE. Tokens never travel in the
browser redirect. `begin_login()` and `complete_login()` are also available separately.
`subscribe()` reports cached identity changes, `me()` validates the account with the
server, and `access_token()` refreshes access on demand. Do not log bearer tokens.

Refresh credentials persist in Windows Credential Manager, macOS Keychain, or Linux
Secret Service, rather than the JSON configuration. Linux requires a running Secret
Service and development DBus libraries when building. Access tokens stay in memory.
Temporary network/server failures retain the saved login; an expired or revoked refresh
credential requires a new login. Cached identity supports offline use but does not grant
server authorization. Run one account manager per OS user and website origin; independent
app processes can race server-side token rotation.

Logout immediately clears in-memory access and persists signed-out state. If the server
is unreachable, revocation is retried on startup or the next account operation. Logout
returns an error if revocation is pending, or if the OS credential store cannot persist
the change. Closing the app does not log out. A working OS credential store is required
to guarantee login/logout persistence across restarts.

The website must first deploy the matching `/api/desktop/auth/` endpoints and apply its
`0001_desktop_auth.sql` migration. The website checkout's `docs/desktop-auth.md` documents
the protocol, token lifetimes, and deployment configuration. Neither deployment nor a
production migration is performed by the desktop application.

Run the account module's tests (requires the application's native build prerequisites):

```sh
cargo test -p bono account::tests
```

### Loopback login protocol

The website must support this protocol before this desktop version can sign in:

1. Bono binds `127.0.0.1:0` and calls `POST /api/desktop/auth/start` with
   `{code_challenge, code_challenge_method: "S256", redirect_uri, state}`.
   `redirect_uri` is `http://127.0.0.1:<port>/callback`; `state` is random per attempt.
   The response is `{verification_uri, expires_in}` (maximum 1800 seconds), with
   `verification_uri` on the configured website origin.
2. The website keeps the callback, state, and PKCE challenge bound to the login request.
   After website sign-in and explicit approval, it redirects to the callback with
   `?code=<short-lived-single-use-code>&state=<original-state>`. Denial redirects with
   `?error=access_denied&state=<original-state>`. Validate the literal loopback address,
   callback path, and dynamic port before accepting a redirect URI.
3. Bono validates the callback path, Host, state, and unambiguous code/error parameters.
   It calls `POST /api/desktop/auth/exchange` with `{code, code_verifier, redirect_uri}`.
   The website must validate PKCE and the exact original redirect URI, consume the code
   once, and return the existing token/profile response. No tokens belong in redirect URLs.
4. Bono saves credentials before showing success in the browser, then closes the listener.
   Cancel, timeout, or dropping the login task also closes it. Existing `refresh`, `me`,
   and `logout` endpoints and credential persistence are unchanged.

The desktop no longer calls the polling `/api/desktop/auth/token` endpoint. Retire it on
the website once supported older desktop releases no longer depend on it; `/exchange`
remains necessary for the authorization-code exchange.

## Building from source

### Prerequisites

- A recent Rust toolchain with Cargo and Rust 2024 edition support. The project does not currently pin a Rust version.
- A C/C++ build toolchain, CMake, and Clang/libclang for generated bindings and native dependencies.
- On Windows: Visual Studio Build Tools with C++ tools and the Windows SDK, plus Ninja on `PATH`. The repository configures CMake to use Ninja for `x86_64-pc-windows-msvc`.
- Internet access to fetch Cargo dependencies and build-time resources. The Windows build downloads the RaceRoom API header, and `jpreprocess-naist-jdic` downloads its Japanese dictionary.

SDL3 and SQLite are built from source through Cargo dependencies.

### Run a development build

From the repository root:

```sh
cargo build -p bono-phonemizer
cargo run -p bono
```

If Just is installed, `just run` also builds the helper and starts the app. Debug builds load assets from the repository's `assets/` directory.

### Build the Le Mans Ultimate plugin

On Windows, the plugin requires SDK headers from an installed copy of Le Mans Ultimate, under `Support/SharedMemoryInterface`. The build script searches Steam libraries automatically. If discovery fails, set `LMU_DIR` to the game's installation folder:

```powershell
$env:LMU_DIR = 'D:\SteamLibrary\steamapps\common\Le Mans Ultimate'
cargo build -p bono-lmu
```

With Just installed, `just lmu` runs the same build. The resulting `target/debug/bono_lmu.dll` sits alongside the development executable, where Bono can find it for installation. The plugin writes its telemetry recordings under `%LOCALAPPDATA%\bono\recordings\lmu\` by default (or the folder chosen in Bono's Recordings window / `BONO_RECORDINGS_DIR`).

### Optional features

The optional `all-languages` feature expands language detection for typed questions and multi-language Parakeet v3 auto-detection to all 25 supported languages (adding the 15 European languages not built into `lingua` by default).

### Package a release

```sh
cargo xtask dist
```

This builds release binaries and recreates `dist/` with the application, assets, phonemizer, espeak-ng data and license, third-party notices, and (on Windows) the LMU plugin. Windows packaging therefore requires the LMU installation and SDK headers.

Windows packaging also includes app-local x64 Visual C++ runtime DLLs for the application and phonemizer. Visual C++ redistributables are located through `VCToolsRedistDir` or Visual Studio (`vswhere`). Missing required runtimes stop packaging. The Visual C++ installer is included in `dist/prerequisites`: run it before using the LMU plugin, which is loaded by the game process. Speech-to-text models and Piper voices are downloaded by the application.

Release builds load assets next to the executable, so use the complete `dist/` folder when running or distributing a release.

## Development

- `src/`: desktop interface, speech pipeline, model providers, engineer tools, simulator adapters, and spotter.
- `sim/`: shared simulator types, SQLite schema, and telemetry recorder.
- `lmu/`: Le Mans Ultimate plugin and its C++ SDK bridge.
- `phonemizer/`: separate GPL-3.0 helper process for speech synthesis (espeak-ng and Piper's Japanese phonemizer).
- `i18n/`: translations and translation macros; strings live in `i18n/intl.json`.
- `include/bono/`: C headers shared by plugins and generated Rust bindings.
- `skill/`: race-engineer instructions, with the telemetry tables they query, embedded at build time.
- `xtask/`: release packaging.

Useful checks:

```sh
cargo fmt --all -- --check
cargo build -p bono-phonemizer
cargo test -p bono
cargo test -p bono-sim -p bono-i18n -p bono-phonemizer
```

Some integration tests are ignored by default because they require live provider credentials, a recorded telemetry database, a voice model, or iRacing's saved telemetry (`BONO_IRACING_TELEMETRY`, a folder of `.ibt` files, for `sim::iracing::tests`). See the tests in `src/provider/`, `src/engineer.rs`, and `src/synthesizer.rs` before enabling them. Building or testing the entire workspace on Windows also builds the LMU plugin and requires its game SDK.

### Replaying a recording

To try changes without driving, start Bono on a saved `telemetry.db` (one recorded from 2026-11-13 on). It plays at real speed, as if the game were recording it, and the engineer and spotter follow it as they would a live session:

```sh
cargo run -- --replay race.db --list         # shows the recording's sessions, then exits
cargo run -- --replay race.db --lap 12       # the last session, from the start of lap 12
cargo run -- --replay race.db --session 2    # another session, from its start
```

`--sim lmu`, `rrre` or `iracing` says which game it came from (LMU by default), for its track descriptions. Bono follows no game while replaying, the pit menu isn't available, and the recording is only read. To start somewhere else, restart Bono with another `--lap`. Everything before the starting lap is copied before playback begins, which takes about 20 seconds per gigabyte of recording before that lap.

Settings are saved as `config.json` in SDL's per-user preference directory for organization/application `bono`/`bono`. Downloaded Parakeet, SenseVoiceSmall, and Piper voice models are stored beneath that directory in `parakeet/`, `sensevoice/`, and `piper/`. Prefer changing settings through the interface.

## License

The main project is licensed under the [MIT License](LICENSE). The separate `bono-phonemizer` helper links espeak-ng and implements Piper's Japanese phonemization, and is licensed under [GPL-3.0-or-later](phonemizer/COPYING). Downloaded voice models and other third-party dependencies carry their own licenses:

- Parakeet TDT 0.6B v3 is by NVIDIA, under CC-BY-4.0; its ONNX conversion is by istupakov.
- SenseVoiceSmall is by FunAudioLLM (Alibaba), under the [FunASR Model License 1.1](https://github.com/modelscope/FunASR/blob/main/MODEL_LICENSE); its ONNX export is by sherpa-onnx.
- Japanese phonemization uses `jpreprocess` (BSD-3-Clause) with the bundled NAIST-JDIC dictionary (NAIST, the UniDic Consortium and lindera-ipadic-neologd). Their notices are in [THIRD_PARTY_NOTICES.txt](THIRD_PARTY_NOTICES.txt), which is included in releases.
