//! In-app Apple Music sign-in, in the profile the player uses. Only Apple's
//! media-user-token cookie is read, and Apple must accept it before a saved
//! credential is replaced. The page is given no channel to this process.
use crate::webview;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tao::event::{Event, WindowEvent};
use tao::event_loop::ControlFlow;
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::WindowBuilder;

const TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_millis(400);

/// Ask for sign-in once, as the page's own button would.
const SCRIPT: &str = r#"
(function poll() {
    try {
        var kit = window.MusicKit && MusicKit.getInstance && MusicKit.getInstance();
        if (kit && !kit.isAuthorized && !window.__melbaAsked) {
            window.__melbaAsked = true;
            kit.authorize().catch(function() {});
        }
    } catch (e) {}
    setTimeout(poll, 800);
})();
"#;

/// Why no token was stored.
enum Failure {
    /// There is no window to sign in with, so another way may be offered.
    Unavailable(String),
    /// The window was used, and closed or given up on.
    Ended(String),
}

/// Open the sign-in window and return once a token Apple accepts is stored.
/// Closing the window ends the command; `Err` means it could not be shown.
pub fn run() -> Result<(), String> {
    match show(crate::musickit::validate_token) {
        Ok(()) => Ok(()),
        Err(Failure::Unavailable(e)) => Err(e),
        Err(Failure::Ended(e)) => {
            eprintln!("melbad: {e} (`melbad auth open --browser` uses your browser instead)");
            std::process::exit(1)
        }
    }
}

/// `validate` decides whether a captured token replaces the stored one.
pub(crate) fn sign_in(validate: impl Fn(&str) -> Result<(), String>) -> Result<(), String> {
    show(validate).map_err(|failure| match failure {
        Failure::Unavailable(e) | Failure::Ended(e) => e,
    })
}

fn show(validate: impl Fn(&str) -> Result<(), String>) -> Result<(), Failure> {
    let mut events = webview::event_loop::<()>();
    let window = WindowBuilder::new()
        .with_title("Melba — Apple Music sign-in")
        .with_inner_size(tao::dpi::LogicalSize::new(1024.0, 780.0))
        .build(&events)
        .map_err(|e| Failure::Unavailable(format!("window: {e}")))?;
    let mut context = webview::context().map_err(Failure::Unavailable)?;
    let view = webview::page(&mut context)
        .with_initialization_script(SCRIPT)
        .build(&window)
        .map_err(|e| Failure::Unavailable(format!("webview: {e}")))?;
    webview::end_with_us(&view).map_err(Failure::Unavailable)?;
    if crate::auth::get().is_none() {
        // Signed out of Melba, but the page would still be signed in to the
        // previous account and hand it straight back.
        view.clear_all_browsing_data()
            .and_then(|()| view.load_url(webview::SITE))
            .map_err(|e| Failure::Unavailable(format!("webview: {e}")))?;
    }

    let deadline = Instant::now() + TIMEOUT;
    let mut next_look = Instant::now() + POLL;
    // A fresh sign-in replaces a dead cookie, so a refused value is skipped.
    let mut rejected = HashSet::new();
    let mut result = Err("the sign-in window was closed".to_owned());
    events.run_return(|event, _, flow| {
        *flow = ControlFlow::WaitUntil(next_look);
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *flow = ControlFlow::Exit;
            return;
        }
        let now = Instant::now();
        if now < next_look {
            return;
        }
        next_look = now + POLL;
        *flow = ControlFlow::WaitUntil(next_look);
        if now >= deadline {
            result = Err("sign-in timed out".into());
            *flow = ControlFlow::Exit;
            return;
        }
        let Some(token) = view.cookies_for_url(webview::SITE).ok().and_then(|jar| {
            jar.iter()
                .find(|cookie| cookie.name() == "media-user-token")
                .map(|cookie| cookie.value().to_owned())
        }) else {
            return;
        };
        if token.len() <= 40 || rejected.contains(&token) {
            return;
        }
        match crate::auth::set_verified(&token, &validate) {
            Ok(true) => {
                crate::diag::info("session_captured", &[]);
                result = Ok(());
                *flow = ControlFlow::Exit;
            }
            Ok(false) => {
                rejected.insert(token);
            }
            Err(e) => {
                crate::diag::warn("token_store_failed", &[("reason", &e)]);
                result = Err(e);
                *flow = ControlFlow::Exit;
            }
        }
    });
    result.map_err(Failure::Ended)
}
