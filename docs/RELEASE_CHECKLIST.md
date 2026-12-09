# Release checklist

Run this on a **clean Windows machine** (a fresh VM or a laptop that has never
had OpenVoiceFlow or the developer toolchain installed) before publishing an
installer. Most "works on my laptop, not on theirs" problems only show up here.

## Before tagging

- [ ] CI is green on the commit being released (`.github/workflows/ci.yml`).
- [ ] Version bumped in `apps/desktop/src-tauri/tauri.conf.json`,
      `apps/desktop/src-tauri/Cargo.toml` and `apps/desktop/package.json`.

## Install

- [ ] Download the installer from the release workflow's artifact.
- [ ] Note any SmartScreen warning (expected until the installer is signed).
- [ ] Install with the network **disconnected**: the speech model and WebView2
      are bundled, so it must install and launch offline.

## First launch

- [ ] The overlay appears near the taskbar.
- [ ] Settings opens on **Setup** by itself (no AI provider is chosen yet).
- [ ] Setup shows: Microphone OK, Speech model OK, AI provider "Fix needed",
      Installed apps OK (after "Checking" for a few seconds).
- [ ] **Test microphone** while speaking shows a green level and "is working".
- [ ] **Test microphone** while silent / muted shows the red "No sound" message.
- [ ] Choose an AI provider, save, **Test connection**; Re-check shows all OK and
      the Setup dot in the sidebar is no longer amber.

## Dictation

- [ ] Open Notepad, hold `Ctrl+Space`, speak a sentence, release: the text is
      typed into Notepad.
- [ ] Mute the microphone and repeat: the overlay says no sound reached
      OpenVoiceFlow (it does not say "Transcribing" forever).
- [ ] Speak quietly from a distance: text is still recognised.

## Commands

- [ ] "Open Notepad" opens Notepad without an AI call (fast).
- [ ] "Open Chrome and search for weather" completes.
- [ ] A command asking to send or delete something asks for approval.

## Diagnostics

- [ ] **Copy diagnostics** puts a report on the clipboard; it contains no
      transcript text, no API key, and shows `%USERPROFILE%` instead of the
      account folder.
- [ ] **Open logs folder** opens `%LOCALAPPDATA%\com.openvoiceflow.app\logs`, and
      `openvoiceflow.log` has startup and recording lines.

## After release

- [ ] Uninstall, reinstall over the top: settings and transcripts survive.

## Not done yet

- Code signing: the installer is unsigned, so Windows SmartScreen warns on first
  run. Signing needs a code-signing certificate (or Azure Trusted Signing) and a
  signing step in `release.yml`.
