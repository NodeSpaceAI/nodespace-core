//! Opening `nodespace://` links from outside the app.
//!
//! A link opened in a terminal, a chat message, an email or a browser reaches
//! the app through the operating system, and anyone can send one. This module
//! is the gate: [`parse_node_link`] accepts only the forms the app itself
//! writes and rejects everything else, and only a validated node id (or a note
//! that the link was malformed) ever reaches the webview. Opening a link only
//! navigates: nothing here creates, changes or runs anything.
//!
//! How a link arrives:
//!
//! * macOS, running or not: the system's open-URL event, which the deep-link
//!   plugin turns into `deep-link://new-url`; [`install`] subscribes to it.
//! * Windows and Linux, not running: the link is the new process's only
//!   argument; the plugin reads it (`get_current`).
//! * Windows and Linux, running: the new process starts with the link as its
//!   argument, the single-instance plugin forwards the argv to the running
//!   process and the new one exits; `handle_relaunch` finds the link with
//!   [`find_link_in_argv`].
//!
//! A link names a record and no database; the record is looked up in the open
//! database only (the frontend does that, see `deep-link-handler.ts`).
//!
//! # Which build opens a link
//!
//! The scheme can be registered by only one app at a time per user:
//!
//! * macOS: the bundle declares the scheme (`CFBundleURLTypes`, written by the
//!   bundler from `plugins.deep-link` in `tauri.conf.json`) and Launch
//!   Services picks one registered app. Which one is the system's decision and
//!   NodeSpace cannot define it; this is documented, not enforced. The app
//!   never calls the default-handler API.
//! * Windows and Linux: every startup of a release build registers the scheme
//!   for the current user, replacing an earlier registration, so the build
//!   launched most recently opens links ([`registration_policy`]). A
//!   development build never registers.
//!
//! # The rule
//!
//! * The `nodespace` scheme belongs to the app identity `com.nodespace.desktop`
//!   (`tauri.conf.json`), not to a product. Sync is the same identity built
//!   from this configuration (one app, ADR-084), so it declares the same scheme.
//! * Core and Sync are never installed together, so the installed
//!   `NodeSpace.app` is the one that opens links.
//! * A running instance always receives them: the operating system on macOS,
//!   the single-instance plugin on Windows and Linux.
//! * Stray duplicate copies of the app on macOS (a download, a mounted disk
//!   image, a build output folder) are left to Launch Services and are not
//!   supported.
//! * A development or test bundle must be unregistered after use:
//!   `lsregister -u <path to the .app>` (under
//!   `/System/Library/Frameworks/CoreServices.framework/Versions/A/Frameworks/LaunchServices.framework/Versions/A/Support/`).
//!
//! `tauri_config_pins_the_app_identity_and_scheme` pins the identity and the
//! scheme.

use serde::Serialize;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Runtime};

/// The longest link accepted. A real link is under 60 bytes.
const MAX_LINK_LEN: usize = 256;

const SCHEME_PREFIX: &str = "nodespace://";

/// The event that tells the frontend a request is waiting. It carries nothing:
/// the frontend pulls the request with [`take_pending_deep_link`], which
/// consumes it, so a request is acted on once however the two race.
pub const DEEP_LINK_EVENT: &str = "deep-link:pending";

/// What the frontend is told about an incoming link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum DeepLinkRequest {
    /// A well-formed link to this record.
    Node { node_id: String },
    /// The link was not in the expected form.
    Invalid,
}

/// Why a link was rejected. Only the fact of rejection is shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidLink;

/// Whether `id` has the shape of a node id: a canonical hyphenated UUID, or a
/// virtual date id `YYYY-MM-DD` that is a real calendar date.
fn is_node_id_shape(id: &str) -> bool {
    let b = id.as_bytes();
    let uuid_shape = b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        });
    if uuid_shape {
        return true;
    }
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
        && chrono::NaiveDate::parse_from_str(id, "%Y-%m-%d").is_ok()
}

/// Strictly parse a link that arrived from outside.
///
/// Accepts `nodespace://<id>` and `nodespace://node/<id>`, one trailing `/`
/// tolerated, the scheme in any case, `<id>` per [`is_node_id_shape`]. Anything
/// after the first `?` is dropped unread: a query string is never acted on and
/// never passed on. Everything else is rejected: userinfo, a port, more path,
/// a fragment anywhere (even after a `?`), percent-encoding, whitespace, control characters, non-ASCII, a
/// link over [`MAX_LINK_LEN`]. A UUID comes back lower-cased.
pub fn parse_node_link(raw: &str) -> Result<String, InvalidLink> {
    if raw.is_empty() || raw.len() > MAX_LINK_LEN || raw.contains('#') {
        return Err(InvalidLink);
    }
    let prefix = raw.get(..SCHEME_PREFIX.len()).ok_or(InvalidLink)?;
    if !prefix.eq_ignore_ascii_case(SCHEME_PREFIX) {
        return Err(InvalidLink);
    }
    let mut rest = &raw[SCHEME_PREFIX.len()..];
    if let Some(query_at) = rest.find('?') {
        rest = &rest[..query_at];
    }
    rest = rest.strip_suffix('/').unwrap_or(rest);
    rest = rest.strip_prefix("node/").unwrap_or(rest);
    if is_node_id_shape(rest) {
        Ok(rest.to_ascii_lowercase())
    } else {
        Err(InvalidLink)
    }
}

/// The first argument after the program name that looks like a `nodespace://`
/// link (the scheme is checked here only to find it; [`parse_node_link`]
/// validates it).
///
/// The value of `--database` is skipped: it is a database id the tray passes,
/// never a link, and `handle_relaunch` takes it as a database id.
pub fn find_link_in_argv(argv: &[String]) -> Option<&str> {
    let mut args = argv.iter().skip(1).map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--database" {
            args.next();
            continue;
        }
        if arg
            .get(..SCHEME_PREFIX.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(SCHEME_PREFIX))
        {
            return Some(arg);
        }
    }
    None
}

/// The request for a raw link: its node, or [`DeepLinkRequest::Invalid`].
pub fn request_for(raw: &str) -> DeepLinkRequest {
    match parse_node_link(raw) {
        Ok(node_id) => DeepLinkRequest::Node { node_id },
        Err(InvalidLink) => DeepLinkRequest::Invalid,
    }
}

/// A request that arrived before the frontend could take it, or that it has
/// not taken yet. A later link replaces an earlier one that was not taken.
///
/// A plain module-level `Mutex`, not managed state: the single-instance
/// callback can fire before `.setup()` has managed anything (see the same
/// choice for `PENDING_TRAY_DATABASE_SELECTION` in `lib.rs`).
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

/// A waiting request and the window it is for. `window` is `None` when no
/// window existed to raise, so the first window to ask may take it.
struct Pending {
    window: Option<String>,
    request: DeepLinkRequest,
}

/// Hand the waiting request to the window labelled `label`, once. A request
/// meant for another window stays where it is, so a window opened later never
/// takes a link raised in a different one.
fn take_for(label: &str) -> Option<DeepLinkRequest> {
    let mut pending = PENDING.lock().unwrap();
    let mine = pending
        .as_ref()
        .is_some_and(|p| p.window.as_deref().is_none_or(|w| w == label));
    if mine {
        pending.take().map(|p| p.request)
    } else {
        None
    }
}

/// Hand the calling window the request meant for it, once.
#[tauri::command]
pub fn take_pending_deep_link(window: tauri::WebviewWindow) -> Option<DeepLinkRequest> {
    take_for(window.label())
}

/// Validate `raw`, raise the window and tell the frontend a request waits.
/// The request is stashed first so a window that has not registered its
/// listener yet still finds it.
pub fn deliver<R: Runtime>(app: &AppHandle<R>, raw: &str) {
    let request = request_for(raw);
    let Some(window) = crate::raise_window(app) else {
        *PENDING.lock().unwrap() = Some(Pending {
            window: None,
            request,
        });
        tracing::warn!("opened link: no window to show it in");
        return;
    };
    *PENDING.lock().unwrap() = Some(Pending {
        window: Some(window.label().to_string()),
        request,
    });
    // `emit_to` the one window, not `emit`: a bare emit reaches every window.
    if let Err(e) = window.emit_to(window.label(), DEEP_LINK_EVENT, ()) {
        tracing::warn!(error = %e, "failed to emit {DEEP_LINK_EVENT}");
    }
}

/// Whether a startup registers the scheme with the operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    Register,
    Skip,
}

/// The declared rule for which build opens a link: on Windows and Linux every
/// startup of a release build registers the scheme, so the build launched
/// most recently wins. macOS never registers at runtime (Launch Services
/// decides from the installed bundles), and a development build never does,
/// so running from a checkout cannot take links from the installed app.
/// `os` is `std::env::consts::OS`.
pub fn registration_policy(os: &str, dev_build: bool) -> Registration {
    match (os, dev_build) {
        (_, true) => Registration::Skip,
        ("windows" | "linux", false) => Registration::Register,
        _ => Registration::Skip,
    }
}

/// Subscribe to opened links, read the link the app was started with, and
/// register the scheme as [`registration_policy`] says. Called from setup,
/// after the window capability is in.
#[cfg(desktop)]
pub fn install<R: Runtime>(app: &tauri::App<R>) {
    use tauri_plugin_deep_link::DeepLinkExt;

    let deep_link = app.deep_link();

    let handle = app.handle().clone();
    deep_link.on_open_url(move |event| {
        for url in event.urls() {
            deliver(&handle, url.as_str());
        }
    });

    // On macOS a link that starts the app arrives as an open-URL event after
    // setup, so reading it here too would deliver it twice.
    if !cfg!(target_os = "macos") {
        match deep_link.get_current() {
            Ok(Some(urls)) => {
                for url in urls {
                    deliver(app.handle(), url.as_str());
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(error = %e, "could not read the link the app was started with")
            }
        }
    }

    apply_registration_policy(std::env::consts::OS, cfg!(debug_assertions), || {
        deep_link.register_all()
    });
}

/// Run `register` if [`registration_policy`] says to; a failure is logged and
/// never stops the app.
fn apply_registration_policy<E: std::fmt::Display>(
    os: &str,
    dev_build: bool,
    register: impl FnOnce() -> Result<(), E>,
) {
    if registration_policy(os, dev_build) == Registration::Register {
        if let Err(e) = register() {
            tracing::warn!(error = %e, "could not register the nodespace:// scheme");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "123e4567-e89b-42d3-a456-426614174000";

    #[test]
    fn tauri_config_pins_the_app_identity_and_scheme() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src-tauri/tauri.conf.json");
        let text = std::fs::read_to_string(&path).expect("read tauri.conf.json");
        let conf: serde_json::Value = serde_json::from_str(&text).expect("parse tauri.conf.json");
        assert_eq!(conf["identifier"], "com.nodespace.desktop");
        assert_eq!(
            conf["plugins"]["deep-link"]["desktop"]["schemes"],
            serde_json::json!(["nodespace"])
        );
    }

    #[test]
    fn accepts_the_canonical_and_legacy_forms() {
        for link in [
            format!("nodespace://{ID}"),
            format!("nodespace://node/{ID}"),
            format!("nodespace://{ID}/"),
            format!("NodeSpace://{}", ID.to_uppercase()),
        ] {
            assert_eq!(parse_node_link(&link), Ok(ID.to_string()), "{link}");
        }
        assert_eq!(
            parse_node_link("nodespace://2026-12-07"),
            Ok("2026-12-07".to_string())
        );
    }

    #[test]
    fn ignores_a_query_string_and_never_returns_it() {
        assert_eq!(
            parse_node_link(&format!("nodespace://{ID}?hierarchy=true")),
            Ok(ID.to_string())
        );
        assert_eq!(
            parse_node_link(&format!("nodespace://{ID}?delete=1&x=%00")),
            Ok(ID.to_string())
        );
        assert_eq!(
            parse_node_link(&format!("nodespace://?x={ID}")),
            Err(InvalidLink)
        );
    }

    #[test]
    fn rejects_everything_else() {
        let long = format!("nodespace://{ID}?{}", "a".repeat(300));
        let cases = [
            "",
            "nodespace://",
            "nodespace://create",
            "nodespace://123e4567",
            "nodespace://123e4567x e89b-42d3-a456-426614174000",
            "nodespace://123e4567xe89b-42d3-a456-426614174000",
            "nodespace://123e4567-e89b-42d3-a456-42661417400g",
            "nodespace://2026-02-30",
            "nodespace://2026-1-07",
            "https://123e4567-e89b-42d3-a456-426614174000",
            "123e4567-e89b-42d3-a456-426614174000",
            "nodespace:/123e4567-e89b-42d3-a456-426614174000",
            "nodespace://user@123e4567-e89b-42d3-a456-426614174000",
            "nodespace://123e4567-e89b-42d3-a456-426614174000:80",
            "nodespace://123e4567-e89b-42d3-a456-426614174000/edit",
            "nodespace://node/123e4567-e89b-42d3-a456-426614174000/x",
            "nodespace://123e4567-e89b-42d3-a456-426614174000//",
            "nodespace://123e4567-e89b-42d3-a456-426614174000#x",
            "nodespace://123e4567-e89b-42d3-a456-426614174000?x#y",
            "nodespace://123e4567-e89b-42d3-a456-426614174000?x=1#",
            "nodespace://%31%32%33e4567-e89b-42d3-a456-426614174000",
            "nodespace:// 123e4567-e89b-42d3-a456-426614174000",
            "nodespace://123e4567-e89b-42d3-a456-426614174000\n",
            "nodespace://node\\123e4567-e89b-42d3-a456-426614174000",
            "nodespace://123e4567-e89b-42d3-a456-42661417400\u{e9}",
            "nodespace://\u{e9}",
            &long,
        ];
        for link in cases {
            assert_eq!(parse_node_link(link), Err(InvalidLink), "{link:?}");
        }
    }

    #[test]
    fn finds_a_link_among_the_arguments_after_the_program_name() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            find_link_in_argv(&argv(&["app", "--database", "d", "nodespace://x"])),
            Some("nodespace://x")
        );
        assert_eq!(find_link_in_argv(&argv(&["app", "--database", "d"])), None);
        // The program name is never a link.
        assert_eq!(find_link_in_argv(&argv(&["nodespace://x"])), None);
        assert_eq!(find_link_in_argv(&argv(&["app", "é"])), None);
        // A database id is never a link, in either spelling.
        assert_eq!(
            find_link_in_argv(&argv(&["app", "--database", "nodespace://x"])),
            None
        );
        assert_eq!(
            find_link_in_argv(&argv(&["app", "--database=nodespace://x"])),
            None
        );
        assert_eq!(
            find_link_in_argv(&argv(&[
                "app",
                "--database",
                "nodespace://x",
                "nodespace://y"
            ])),
            Some("nodespace://y")
        );
    }

    #[test]
    fn a_request_carries_only_a_validated_id_or_the_invalid_marker() {
        assert_eq!(
            request_for(&format!("nodespace://{ID}?x=1")),
            DeepLinkRequest::Node {
                node_id: ID.to_string()
            }
        );
        assert_eq!(request_for("nodespace://create"), DeepLinkRequest::Invalid);
        assert_eq!(
            serde_json::to_value(request_for(&format!("nodespace://{ID}"))).unwrap(),
            serde_json::json!({"kind": "node", "nodeId": ID})
        );
        assert_eq!(
            serde_json::to_value(DeepLinkRequest::Invalid).unwrap(),
            serde_json::json!({"kind": "invalid"})
        );
    }

    #[test]
    fn registration_runs_only_when_the_policy_says_so_and_a_failure_is_not_fatal() {
        let calls = std::cell::Cell::new(0);
        let register = || -> Result<(), String> {
            calls.set(calls.get() + 1);
            Ok(())
        };
        apply_registration_policy("linux", false, register);
        assert_eq!(calls.get(), 1);
        apply_registration_policy("windows", false, register);
        assert_eq!(calls.get(), 2);
        apply_registration_policy("macos", false, register);
        apply_registration_policy("linux", true, register);
        assert_eq!(
            calls.get(),
            2,
            "macOS and development builds never register"
        );

        apply_registration_policy("linux", false, || Err::<(), _>("no xdg-mime"));
    }

    #[test]
    fn the_latest_launched_build_registers_on_windows_and_linux_only() {
        use Registration::{Register, Skip};
        assert_eq!(registration_policy("windows", false), Register);
        assert_eq!(registration_policy("linux", false), Register);
        assert_eq!(registration_policy("macos", false), Skip);
        // A development build never takes the scheme, on any system.
        for os in ["windows", "linux", "macos"] {
            assert_eq!(registration_policy(os, true), Skip, "{os}");
        }
        assert_eq!(registration_policy("freebsd", false), Skip);
    }

    /// One test for everything that touches the process-wide `PENDING`, so
    /// parallel tests cannot race on it.
    #[test]
    fn deliver_stashes_once_and_replaces_an_untaken_request() {
        let _ = take_for("main");

        // No window: still stashed, so a window created later finds it.
        let windowless = tauri::test::mock_app();
        deliver(&windowless.handle().clone(), &format!("nodespace://{ID}"));
        assert_eq!(
            take_for("main"),
            Some(DeepLinkRequest::Node {
                node_id: ID.to_string()
            })
        );
        assert_eq!(take_for("main"), None, "taking consumes the request");
        deliver(&windowless.handle().clone(), &format!("nodespace://{ID}"));
        assert!(
            take_for("whichever").is_some(),
            "with no window, any window may take it"
        );

        // With a window: the ping reaches that window's listener.
        let app = tauri::test::mock_app();
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("mock window");
        let pings = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = pings.clone();
        tauri::Listener::listen(&window, DEEP_LINK_EVENT, move |_| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        deliver(&app.handle().clone(), "nodespace://create");
        deliver(&app.handle().clone(), &format!("nodespace://{ID}"));
        assert_eq!(pings.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            take_for("main"),
            Some(DeepLinkRequest::Node {
                node_id: ID.to_string()
            }),
            "the later link replaced the earlier one"
        );

        // A request is for the window it was raised in: another window asking
        // gets nothing and leaves it there.
        deliver(&app.handle().clone(), &format!("nodespace://{ID}"));
        assert_eq!(take_for("other"), None);
        assert_eq!(
            take_for("main"),
            Some(DeepLinkRequest::Node {
                node_id: ID.to_string()
            })
        );

        // A link the single-instance plugin forwards in a relaunch's argv is
        // delivered; a relaunch without one leaves nothing pending.
        let relaunch = |extra: &[&str]| {
            let mut argv = vec!["/path/to/nodespace-app".to_string()];
            argv.extend(extra.iter().map(|a| a.to_string()));
            crate::handle_relaunch(&app.handle().clone(), &argv);
        };
        relaunch(&[]);
        assert_eq!(take_for("main"), None);
        relaunch(&[&format!("nodespace://{ID}")]);
        assert_eq!(
            take_for("main"),
            Some(DeepLinkRequest::Node {
                node_id: ID.to_string()
            })
        );
        relaunch(&["nodespace://node/../../etc"]);
        assert_eq!(take_for("main"), Some(DeepLinkRequest::Invalid));

        // A malformed link is stashed as the invalid marker, not dropped.
        deliver(&app.handle().clone(), "nodespace://create");
        assert_eq!(take_for("main"), Some(DeepLinkRequest::Invalid));
    }
}
