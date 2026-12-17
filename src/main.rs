//! GitAgent — an agentic graph for commit and deploy workflows.
//!
//! The window is two screens: a repository list, and a run view for one
//! repository. The flow it runs is hardcoded today (see `services::flow`); the
//! engine underneath it is not.
// Release builds on Windows are GUI programs: no cmd window opens beside the app.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod cli;
mod components;
mod kit;
mod mcp;
mod screens;
mod services;
mod telemetry;

use dioxus::desktop::LogicalSize;
use dioxus::prelude::*;

use screens::{first_run::FirstRun, welcome::Welcome, workspace::Workspace};
use services::llm::LlmConfig;
use services::store;

const MAIN_CSS: &str = include_str!("../assets/main.css");

/// Keeps a pane resize from selecting text. A press on a divider or on the
/// run panel's edge is cancelled in the page itself, before WebKit can start
/// a selection — cancelling it from the event handler comes too late there —
/// and while it is held `ga-resizing` turns selection off for the whole
/// window, sidebar included. Anything selected by then is cleared on release.
/// Installed once per window.
const RESIZE_GUARD_JS: &str = "\
    if (!window._gaResizeGuard) {\
        window._gaResizeGuard = true;\
        let held = false;\
        const clear = () => { const s = window.getSelection(); if (s && !s.isCollapsed) s.removeAllRanges(); };\
        window.addEventListener('mousedown', (e) => {\
            if (e.button !== 0 || !(e.target instanceof Element)) return;\
            if (!e.target.closest('.divider, .run-drawer-grip')) return;\
            e.preventDefault();\
            held = true;\
            clear();\
            document.documentElement.classList.add('ga-resizing');\
        }, true);\
        window.addEventListener('selectstart', (e) => { if (held) e.preventDefault(); }, true);\
        const end = () => {\
            if (!held) return;\
            held = false;\
            document.documentElement.classList.remove('ga-resizing');\
            clear();\
        };\
        window.addEventListener('mouseup', end, true);\
        window.addEventListener('blur', end);\
    }";

fn webview_data_dir() -> std::path::PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("GitAgent")
}

/// The native title bar: app, version, licence, and — for a window opened on
/// another folder — which one. Text only: the bar belongs to the OS, so this is
/// the one place Pro can be shown up there on every platform.
pub fn window_title(name: Option<&str>) -> String {
    let mut title = format!("GitAgent {}", env!("CARGO_PKG_VERSION"));
    title.push_str(match services::licence::current() {
        services::licence::Status::Pro(_) => " \u{b7} \u{2726} Pro",
        services::licence::Status::Lapsed(_) => " \u{b7} Pro inactive",
        _ => "",
    });
    if let Some(name) = name {
        title.push_str(" \u{2014} ");
        title.push_str(name);
    }
    title
}

/// Re-reads the licence into this window's title, keeping the folder name a
/// second window carries after the dash.
pub fn refresh_window_title() {
    let window = dioxus::desktop::window();
    let current = window.title();
    let name = current
        .split_once(" \u{2014} ")
        .map(|(_, name)| name.to_string());
    window.set_title(&window_title(name.as_deref()));
}

fn window_config(title: &str) -> dioxus::desktop::Config {
    dioxus::desktop::Config::new()
        .with_data_directory(webview_data_dir())
        .with_window(
            dioxus::desktop::WindowBuilder::new()
                .with_title(title)
                .with_inner_size(LogicalSize::new(1240.0, 820.0))
                .with_window_icon(window_icon()),
        )
}

/// The window icon, decoded from the embedded logo.
///
/// build.rs embeds `assets/icon.ico` into the .exe resource, which covers the
/// Start menu and shortcuts — but the *window* (title bar, alt-tab, taskbar
/// button) shows only what the app sets at runtime, and Windows falls back to
/// a blank default when it sets nothing.
///
/// Downscaled to 64px on the way in: tao hands Windows this single bitmap for
/// every size it needs, and letting it stretch a 1024px source down to a 16px
/// title bar is what makes the icon look muddy.
fn window_icon() -> Option<dioxus::desktop::tao::window::Icon> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");
    const SIZE: u32 = 64;

    let img = image::load_from_memory(ICON_PNG).ok()?.resize_exact(
        SIZE,
        SIZE,
        image::imageops::FilterType::Lanczos3,
    );
    dioxus::desktop::tao::window::Icon::from_rgba(img.into_rgba8().into_raw(), SIZE, SIZE).ok()
}

/// Opens another window on `path`, in this same process.
///
/// One process, many windows — not many processes. Two copies of the binary
/// would race each other on `repos.json` and `settings.json`, and would fight
/// over the webview data directory, which WebView2 locks outright on Windows.
/// Windows inside one process share none of that: each gets its own VirtualDom
/// and its own signals, and the OS sees a single app.
pub fn open_in_new_window(path: String) {
    let name = std::path::Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.clone());
    let dom = VirtualDom::new_with_props(
        WindowRoot,
        WindowRootProps {
            initial: Some(path),
        },
    );
    dioxus::desktop::window().new_window(dom, window_config(&window_title(Some(&name))));
}

/// A Windows GUI build has no console of its own: borrow the one of the
/// terminal it was started from, so command-line output still shows there.
/// Does nothing when started some other way (no parent console).
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: AttachConsole takes a process id by value and touches no memory
    // of ours; it fails harmlessly when there is no parent console.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

fn main() {
    kit::init();
    // Before the licence is first read, so a number saved by an older
    // GitAgent is still there.
    services::licence::adopt_legacy();
    // Before anything can shell out: a bundle launched from Finder does not
    // inherit the terminal's PATH, so gh, az and cargo would all read as
    // "not installed".
    services::env::adopt_login_path();
    services::env::quiet_cli_prompts();
    // `gitagent mcp`: the flows over stdio for an MCP client, and no window.
    // Before the notification bundle is claimed, which needs one.
    if std::env::args().nth(1).as_deref() == Some("mcp") {
        services::env::adopt_login_env();
        telemetry::init();
        return mcp::serve();
    }
    // `gitagent run`: one flow from a terminal, its approvals asked there.
    if std::env::args().nth(1).as_deref() == Some("run") {
        attach_parent_console();
        services::env::adopt_login_env();
        telemetry::init();
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(cli::main(&args));
    }
    // Claim the notification bundle before any run can raise one — see
    // services::notify for why an unclaimed one is worse than silence.
    services::notify::init();
    services::env::adopt_login_env();
    // After the environment is adopted: an opt-out exported from a shell
    // profile only reaches a Finder-launched app through that step.
    telemetry::init();
    telemetry::record(telemetry::Event::AppStarted);

    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", "info,hyper_util=warn,hyper=warn,reqwest=warn");
    }

    // Claims left behind by a GitAgent that was quit or killed part-way
    // through a run: dropped now, so a repository is never refused by a run
    // that ended before this window opened.
    services::busy::sweep();

    let cfg = window_config(&window_title(None));
    LaunchBuilder::desktop().with_cfg(cfg).launch(App);
}

/// The first window's root. Every other window is a `WindowRoot` too — this
/// exists only because the launcher needs a component that takes no props.
#[component]
fn App() -> Element {
    rsx! { WindowRoot { initial: Option::<String>::None } }
}

/// One window. Each has its own VirtualDom, so its own signals, its own theme
/// state and its own open workspace — and its own welcome screen to go back to.
#[component]
pub fn WindowRoot(initial: Option<String>) -> Element {
    let mut workspace = use_signal(|| initial);
    let mut llm_config = use_signal(|| store::load_settings_for(workspace.read().as_deref()));

    // Each folder keeps its own model, so opening a different folder in this
    // window has to pick up that folder's choice — and leave the window next
    // to it on whatever it was set to.
    use_effect(move || {
        let folder = workspace.read().clone();
        llm_config.set(store::load_settings_for(folder.as_deref()));
    });

    // Follow the OS theme until the user overrides it, exactly as ais-monitor does.
    let system_light = dark_light::detect() != dark_light::Mode::Dark;
    let mut is_light = use_signal(|| system_light);
    let theme_overridden = use_signal(|| false);

    // Sends whatever has been recorded, when statistics are on — a no-op
    // otherwise. Delayed like the other startup network calls.
    use_coroutine(move |_rx: UnboundedReceiver<()>| async move {
        telemetry::flush_forever().await;
    });

    // Unanswered, in a build that can send, and asked only after the first-run
    // screen so a new install is not greeted by two questions at once.
    let mut ask_consent = use_signal(telemetry::should_ask);

    use_effect(move || {
        let css = MAIN_CSS.replace('`', "\\`").replace("${", "\\${");
        document::eval(&format!(
            "if(!document.getElementById('ga-css')){{var s=document.createElement('style');\
             s.id='ga-css';s.textContent=`{}`;document.head.appendChild(s);}}",
            css
        ));
    });

    use_effect(move || {
        document::eval(RESIZE_GUARD_JS);
    });

    use_effect(move || {
        let cls = if *is_light.read() { "light" } else { "" };
        document::eval(&format!("document.body.className = '{}';", cls));
    });

    use_coroutine(move |_rx: UnboundedReceiver<()>| async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
            if *theme_overridden.read() {
                continue;
            }
            let detected =
                tokio::task::spawn_blocking(|| dark_light::detect() != dark_light::Mode::Dark)
                    .await
                    .unwrap_or(*is_light.read());
            if detected != *is_light.read() {
                is_light.set(detected);
            }
        }
    });

    // Asked once, before anything else can be reached: every flow depends on
    // the answer, and a run that discovers it mid-way is a run that has already
    // wasted your time.
    let mut configured = use_signal(store::is_configured);

    // Being on by default is only fair if the notice was put in front of the
    // person first. Recorded while the banner is actually on screen — after the
    // first-run screen, not before — so collection starts from the next event,
    // never from one the person had no chance to read about.
    use_effect(move || {
        if *ask_consent.read() && *configured.read() {
            telemetry::mark_informed();
        }
    });

    let open = workspace.read().clone();

    rsx! {
        // A newer release and the notice from mayorana.ch, under the header.
        // GitAgent counts the update events in its own statistics.
        desktop_kit::ui::Banners {
            on_update_offered: move |to| telemetry::record(telemetry::Event::UpdateOffered { to }),
            on_update_clicked: move |to| telemetry::record(telemetry::Event::UpdateClicked { to }),
        }

        // Shown once, at the bottom so it never sits under the update or
        // notice banners. Statistics are on by default (telemetry's
        // DEFAULT_CONSENT), so this is a notice with a way out, not a question:
        // the wording below must change if that default does. Either button
        // is remembered, and turning it off is one click.
        if *ask_consent.read() && *configured.read() {
            div { class: "kit-banner kit-consent", role: "status",
                span { class: "kit-banner-text",
                    strong { "GitAgent shares anonymous usage statistics. " }
                    "Which steps run and whether they succeed, never repositories, \
                     file names, code or messages. You can turn it off here or any \
                     time in Settings."
                }
                button {
                    class: "kit-banner-link",
                    onclick: move |_| {
                        telemetry::set_consent(true);
                        ask_consent.set(false);
                    },
                    "OK"
                }
                button {
                    class: "kit-banner-link",
                    onclick: move |_| {
                        telemetry::set_consent(false);
                        ask_consent.set(false);
                    },
                    "Turn off"
                }
            }
        }

        if !*configured.read() {
            FirstRun {
                llm_config,
                on_done: move |_| configured.set(true),
            }
        } else {
        match open {
            None => rsx! {
                Welcome {
                    llm_config,
                    is_light,
                    theme_overridden,
                }
            },
            Some(path) => rsx! {
                Workspace {
                    workspace: path,
                    llm_config,
                    is_light,
                    theme_overridden,
                    on_change_workspace: move |_| {
                        dioxus::desktop::window().set_title(&window_title(None));
                        workspace.set(None);
                    },
                }
            },
        }
        }
    }
}

/// Shared by both screens: `LlmConfig` lives in a signal so the settings panel
/// can be opened from either one. Each window holds its own copy; `settings.json`
/// on disk is the point they agree, and a run re-reads it before starting.
pub type ConfigSignal = Signal<LlmConfig>;
