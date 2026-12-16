//! Spoken replies with the Windows speech synthesizer (SAPI), offline and
//! without an API key. One thread owns the voice; `speak` and `stop` send it
//! messages, so callers never block on audio.
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};

enum Message {
    Speak(String),
    Stop,
}

static VOICE: OnceLock<Mutex<Sender<Message>>> = OnceLock::new();

/// Longest reply spoken; longer text is cut at a sentence end.
const MAX_SPOKEN_CHARS: usize = 300;

fn voice() -> &'static Mutex<Sender<Message>> {
    VOICE.get_or_init(|| {
        let (tx, rx) = channel::<Message>();
        std::thread::Builder::new()
            .name("voice-out".into())
            .spawn(move || platform::run(rx))
            .expect("failed to start the voice thread");
        Mutex::new(tx)
    })
}

/// Speaks `text`, replacing anything still being spoken.
pub fn speak(text: &str) {
    let text = spoken_text(text);
    if text.is_empty() {
        return;
    }
    let _ = voice().lock().unwrap().send(Message::Speak(text));
}

/// Stops speaking (the user pressed the push-to-talk key again).
pub fn stop() {
    if let Some(voice) = VOICE.get() {
        let _ = voice.lock().unwrap().send(Message::Stop);
    }
}

/// Plain, short text for the synthesizer: no markup, at most a few sentences.
pub fn spoken_text(text: &str) -> String {
    let plain: String = text
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '#' | '<' | '>' | '_'))
        .collect();
    let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    if plain.chars().count() <= MAX_SPOKEN_CHARS {
        return plain;
    }
    let cut: String = plain.chars().take(MAX_SPOKEN_CHARS).collect();
    match cut.rfind(['.', '!', '?']) {
        Some(end) if end > MAX_SPOKEN_CHARS / 3 => cut[..=end].to_string(),
        _ => format!("{}…", cut.trim_end()),
    }
}

#[cfg(windows)]
mod platform {
    use super::Message;
    use std::sync::mpsc::Receiver;
    use windows::core::HSTRING;
    use windows::Win32::Media::Speech::{
        ISpVoice, SpVoice, SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    pub fn run(rx: Receiver<Message>) {
        // SAFETY: COM is initialized once on this thread, which owns the
        // voice for its whole life.
        let voice: Option<ISpVoice> = unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            match CoCreateInstance(&SpVoice, None, CLSCTX_ALL) {
                Ok(voice) => Some(voice),
                Err(e) => {
                    log::warn!("speech synthesizer unavailable: {e}");
                    None
                }
            }
        };
        let flags = (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0 | SPF_IS_NOT_XML.0) as u32;
        for message in rx {
            let Some(voice) = &voice else { continue };
            // SAFETY: the voice belongs to this thread; asynchronous Speak
            // returns at once and plays on SAPI's own thread.
            let result = unsafe {
                match &message {
                    Message::Speak(text) => voice.Speak(&HSTRING::from(text.as_str()), flags, None),
                    Message::Stop => voice.Speak(
                        windows::core::PCWSTR::null(),
                        (SPF_ASYNC.0 | SPF_PURGEBEFORESPEAK.0) as u32,
                        None,
                    ),
                }
            };
            if let Err(e) = result {
                log::warn!("speech synthesizer failed: {e}");
            }
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::Message;
    use std::sync::mpsc::Receiver;

    pub fn run(rx: Receiver<Message>) {
        for message in rx {
            if let Message::Speak(text) = message {
                log::info!("(would speak) {text}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_text_is_plain_and_short() {
        assert_eq!(spoken_text("  **Done.**  Opened `Notepad`. "), "Done. Opened Notepad.");
        let long = "This is a sentence. ".repeat(40);
        let spoken = spoken_text(&long);
        assert!(spoken.chars().count() <= MAX_SPOKEN_CHARS);
        assert!(spoken.ends_with('.'));
        assert_eq!(spoken_text("   "), "");
    }
}
