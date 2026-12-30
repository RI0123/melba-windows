//! Sign-in on behalf of the desktop app, over private pipes. The page is
//! Apple's own, in a Melba window; the app never sees a credential.
use melba_auth::{Event, Input, MAX_PACKET};
use std::io::{BufRead, IsTerminal, Read, Write};

/// There is no separate decrypt-service account to bind a token to here.
pub fn forget_binding() -> Result<(), String> {
    Ok(())
}

fn emit(event: Event) -> Result<(), String> {
    let mut bytes = serde_json::to_vec(&event).map_err(|_| "cannot encode sign-in event")?;
    bytes.push(b'\n');
    if bytes.len() > MAX_PACKET {
        return Err("sign-in event too large".into());
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&bytes)
        .and_then(|()| out.flush())
        .map_err(|_| "sign-in channel closed".into())
}

/// The app closes its end to cancel. Nothing else can interrupt the window's
/// event loop, so its closing ends this process and the window with it.
fn wait_for_commit() -> std::sync::mpsc::Receiver<()> {
    let (commit, committed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut input = std::io::BufReader::new(std::io::stdin().lock());
        let mut line = Vec::new();
        let read = input
            .by_ref()
            .take(MAX_PACKET as u64 + 1)
            .read_until(b'\n', &mut line);
        let accepted =
            read.is_ok() && matches!(serde_json::from_slice::<Input>(&line), Ok(Input::Commit));
        melba_auth::erase(&mut line);
        if !accepted {
            std::process::exit(1);
        }
        let _ = commit.send(());
        // Keep reading so that a cancel between commit and storing the token
        // is not mistaken for consent to something else later.
        let _ = std::io::copy(&mut input, &mut std::io::sink());
    });
    committed
}

pub fn run(restore: bool) -> Result<(), String> {
    if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        return Err("GUI sign-in requires private pipes".into());
    }
    let result = if restore {
        let valid =
            crate::auth::get().is_some_and(|token| crate::musickit::validate_token(&token).is_ok());
        emit(if valid {
            Event::Complete
        } else {
            Event::SignedOut
        })
    } else {
        let committed = wait_for_commit();
        emit(Event::Browser {
            url: "https://music.apple.com".into(),
        })
        .and_then(|()| {
            crate::auth_webview::sign_in(|token| {
                crate::musickit::validate_token(token)?;
                emit(Event::ReadyToCommit)?;
                committed
                    .recv_timeout(std::time::Duration::from_secs(30))
                    .map_err(|_| "sign-in cancelled".into())
            })
        })
        .and_then(|()| emit(Event::Complete))
    };
    if result.is_err() {
        // Never put page responses, credentials or tokens into the protocol.
        let _ = emit(Event::Failed {
            message: "Sign-in did not complete. Your previous token was kept. \
                      Try again, and keep the Apple Music window open until it closes by itself."
                .into(),
        });
    }
    result
}
