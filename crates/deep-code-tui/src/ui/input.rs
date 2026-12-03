//! Terminal event routing and key handling: turns crossterm events into
//! [`App`] state mutations, including the Windows paste-burst heuristic.

use std::time::Duration;

use anyhow::Result;
use crossterm::event::{
    self, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use crossterm::execute;
use ratatui::{Terminal, backend::Backend};

use crate::app::{App, QuitKey, YoloConfirmation, YoloKey};
use deep_code_agent::i18n::{TextId, tr_with};

use super::AppTerminal;

pub(super) struct YoloKeys {
    held: [bool; 2],
    reports_releases: bool,
}

impl YoloKeys {
    pub(super) fn new(reports_releases: bool) -> Self {
        Self {
            held: [false; 2],
            reports_releases,
        }
    }

    fn fresh_press(&mut self, key: YoloKey, kind: KeyEventKind) -> bool {
        let was_held =
            std::mem::replace(&mut self.held[key as usize], kind != KeyEventKind::Release);
        self.reports_releases |= kind == KeyEventKind::Release;
        kind == KeyEventKind::Press && (!self.reports_releases || !was_held)
    }

    fn focus_changed(&mut self, app: &mut App, held: [bool; 2]) {
        self.held = held;
        app.cancel_yolo_confirmation();
    }
}

fn focused_yolo_keys() -> [bool; 2] {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F2, VK_F7};

        // Key releases may have gone to another window. The high bit is the
        // current key-down state.
        [VK_F2, VK_F7].map(|key| {
            // SAFETY: Both inputs are defined Windows virtual keys.
            let state = unsafe { GetAsyncKeyState(i32::from(key)) };
            state < 0
        })
    }
    #[cfg(not(windows))]
    [false; 2]
}

#[cfg(windows)]
pub(super) fn console_input_empty() -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::GetNumberOfConsoleInputEvents;

    // A nonblocking Crossterm poll can skip a native record (such as Shift
    // release) and return false while the console still has queued keys.
    let console = std::fs::File::open("CONIN$")?;
    let mut count = 0;
    // SAFETY: The console handle and writable count both live through the call.
    if unsafe { GetNumberOfConsoleInputEvents(console.as_raw_handle(), &mut count) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(count == 0)
    }
}

/// Route one terminal event; returns whether a redraw is needed.
pub(super) fn dispatch_terminal_event(
    app: &mut App,
    terminal: &mut AppTerminal,
    yolo_keys: &mut YoloKeys,
    event: Event,
) -> Result<bool> {
    if let Event::Key(key) = &event {
        let yolo_key = match key.code {
            KeyCode::F(2) => Some(YoloKey::F2),
            KeyCode::F(7) => Some(YoloKey::F7),
            _ => None,
        };
        if let Some(yolo_key) = yolo_key {
            return Ok(handle_yolo_key(app, terminal, yolo_keys, yolo_key, *key));
        }
        yolo_keys.reports_releases |= key.kind == KeyEventKind::Release;
    }
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            // Windows fallback: crossterm's console event source does not
            // deliver bracketed paste there, so a paste replays as a flood of
            // already-queued key events — and every newline in the pasted
            // text would hit the Enter/submit path. If more keys are queued
            // at zero delay behind this one, gather the burst and decide
            // whether it is a paste. On unix, real pastes arrive as
            // `Event::Paste`, so this path stays cold.
            //
            // On Windows, crossterm's background reader thread reads from
            // the console in batches; `poll(Duration::ZERO)` can return
            // false while the thread is fetching the next batch, splitting
            // a single paste into fragments.  Retry once with 1 ms to let
            // the thread catch up before declaring the key as solo.
            if key_text_payload(&key).is_some()
                && (event::poll(Duration::ZERO)? || event::poll(Duration::from_millis(1))?)
            {
                let (keys, leftover) = drain_key_burst(key)?;
                let text: String = keys.iter().filter_map(key_text_payload).collect();
                if burst_looks_like_paste(&text) {
                    handle_paste(app, text);
                } else {
                    // Human-plausible burst (fast typing): keep exact key
                    // semantics, including a trailing Enter meaning submit.
                    for key in keys {
                        handle_key(app, key);
                    }
                }
                if let Some(event) = leftover {
                    dispatch_terminal_event(app, terminal, yolo_keys, event)?;
                }
            } else {
                handle_key(app, key);
            }
            Ok(true)
        }
        Event::Key(_) => Ok(false),
        Event::Paste(text) => {
            handle_paste(app, text);
            Ok(true)
        }
        Event::Mouse(mouse) => {
            if let Some(text) = handle_mouse(app, mouse) {
                crate::clipboard::copy(&text);
                // The clipboard helper (clip.exe / pbcopy / xclip) is a child
                // process that can reset the console mode on Windows;
                // re-assert mouse capture.
                let _ = execute!(terminal.backend_mut(), EnableMouseCapture);
                app.status = tr_with(
                    app.lang,
                    TextId::CopiedSelection,
                    &[("count", &text.chars().count().to_string())],
                );
            }
            Ok(true)
        }
        Event::Resize(..) => {
            app.yolo_confirmation.set_visible(None);
            Ok(true)
        }
        Event::FocusLost | Event::FocusGained => {
            let held = if matches!(event, Event::FocusGained) {
                focused_yolo_keys()
            } else {
                [false; 2]
            };
            yolo_keys.focus_changed(app, held);
            Ok(true)
        }
    }
}

fn handle_yolo_key<B: Backend>(
    app: &mut App,
    terminal: &Terminal<B>,
    keys: &mut YoloKeys,
    yolo_key: YoloKey,
    key: KeyEvent,
) -> bool {
    if !keys.fresh_press(yolo_key, key.kind) {
        return false;
    }
    app.clear_quit_guard();
    if !key.modifiers.is_empty() {
        app.cancel_yolo_confirmation();
    } else if let YoloConfirmation::Ready { size, .. } = app.yolo_confirmation
        && terminal.size().ok() != Some(size)
    {
        // The key can reach us before the terminal's resize event.
        app.yolo_confirmation.set_visible(None);
    } else {
        app.handle_yolo_key(yolo_key);
    }
    true
}

/// A terminal may deliver an IME commit as a burst of text keys.
fn handle_paste(app: &mut App, text: String) {
    if app.restore_overlay_open() {
        return;
    }
    app.cancel_yolo_confirmation();
    if app.history_search_focused() {
        app.history_search_append(&App::normalize_paste_line_endings(text));
    } else {
        app.paste_str(text);
    }
}

/// Route one mouse event; returns the text a finished drag selected, for the
/// caller to put on the clipboard.
fn handle_mouse(app: &mut App, mouse: MouseEvent) -> Option<String> {
    if let Some(reader) = &mut app.restore_reader {
        match mouse.kind {
            MouseEventKind::ScrollUp => reader.scroll_by(-3),
            MouseEventKind::ScrollDown => reader.scroll_by(3),
            _ => {}
        }
        return None;
    }
    if app.restore_picker.is_some() {
        match mouse.kind {
            MouseEventKind::ScrollUp => app.move_restore_picker(-1),
            MouseEventKind::ScrollDown => app.move_restore_picker(1),
            _ => {}
        }
        return None;
    }
    // The `/resume` overlay covers the transcript and composer, but the last
    // frame's snapshots outlive it: a drag across the overlay must not copy
    // hidden text, fold an unseen block, or scroll the transcript.
    if app.resume_picker_open() {
        return None;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => app.scroll_up(),
        MouseEventKind::ScrollDown => app.scroll_down(),
        MouseEventKind::Down(MouseButton::Left) => app.mouse_press(mouse.column, mouse.row),
        MouseEventKind::Drag(MouseButton::Left) => app.selection_update(mouse.column, mouse.row),
        MouseEventKind::Up(MouseButton::Left) => {
            return app.mouse_release(mouse.column, mouse.row);
        }
        _ => {}
    }
    None
}

/// The character a key event would type, for paste-burst reconstruction.
/// `None` for shortcuts and navigation keys (they end a burst).
fn key_text_payload(key: &KeyEvent) -> Option<char> {
    if key.modifiers.contains(KeyModifiers::CONTROL) || key.modifiers.contains(KeyModifiers::ALT) {
        return None;
    }
    match key.code {
        KeyCode::Char(ch) => Some(ch),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

/// A zero-delay key burst no human could produce. 12 keys inside one poll
/// window ≈ 300 keys/sec sustained; the fastest typists burst under half of
/// that, while a console paste floods the queue instantly.
const PASTE_BURST_MIN_CHARS: usize = 12;

/// Decide whether a gathered key burst is a paste.
///
/// A multi-line burst (interior newline) is always a paste — a human typing
/// Enter would have ended the input instead of continuing.  A very long
/// instant burst without newlines is also a paste.  Crucially, **a trailing
/// newline with non-empty content** ("hello\n") is treated as paste too:
/// on Windows, crossterm's console event source does not deliver
/// `Event::Paste`, so every paste hits this burst path, and many clipboard
/// texts carry a trailing newline.  Without this rule a short trailing-`\n`
/// paste would replay keys → Enter triggers `submit()`, starting a
/// conversation or truncating the pasted content.
fn burst_looks_like_paste(text: &str) -> bool {
    let interior = text.trim_end_matches('\n');
    // Multi-line content (interior newline) → paste
    if interior.contains('\n') {
        return true;
    }
    // Implausibly long instant burst → paste
    if text.chars().count() >= PASTE_BURST_MIN_CHARS {
        return true;
    }
    // Trailing newline with non-empty content → paste
    // ("x\n" cannot be a fast typist's "x⏎" because a zero-delay burst
    //  of >1 textual keys is always a paste on modern hardware.)
    text.ends_with('\n') && !interior.is_empty()
}

/// Drain the immediately-available (or near-immediately-available) textual
/// key events following `first`.  Uses a 1 ms poll inside so that on
/// Windows, where crossterm's background reader thread may enqueue events
/// in batches, we don't return prematurely and split a single paste burst
/// into fragments (which would cause one fragment to be replayed as keys
/// and another to create a folded paste block).
fn drain_key_burst(first: KeyEvent) -> Result<(Vec<KeyEvent>, Option<Event>)> {
    let mut keys = vec![first];
    let mut leftover = None;
    while event::poll(Duration::from_millis(1))? {
        match event::read()? {
            Event::Key(key)
                if key.kind == KeyEventKind::Press || matches!(key.code, KeyCode::F(2 | 7)) =>
            {
                if key_text_payload(&key).is_some() {
                    keys.push(key);
                } else {
                    leftover = Some(Event::Key(key));
                    break;
                }
            }
            // Interleaved key releases (Windows console reports them).
            Event::Key(_) => {}
            other => {
                leftover = Some(other);
                break;
            }
        }
    }
    Ok((keys, leftover))
}

/// Shift+Tab, which most terminals deliver as `BackTab` but some as `Tab` with
/// the Shift modifier. Cycles the permission mode.
fn is_shift_tab(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::BackTab)
        || (matches!(key.code, KeyCode::Tab) && key.modifiers.contains(KeyModifiers::SHIFT))
}

fn handle_key(app: &mut App, key: KeyEvent) {
    // Any key other than the one that armed the "press again to quit" guard
    // disarms it: only a second consecutive press of the same key quits.
    let is_ctrl_c = matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        && key.modifiers.contains(KeyModifiers::CONTROL);
    let quit_key = if is_ctrl_c {
        Some(QuitKey::CtrlC)
    } else if key.code == KeyCode::Esc {
        Some(QuitKey::Esc)
    } else {
        None
    };
    if quit_key.is_none() || app.quit_armed.as_ref().map(|(armed, _)| *armed) != quit_key {
        app.clear_quit_guard();
    }
    let shift_tab = is_shift_tab(&key);
    if !shift_tab {
        app.cancel_yolo_confirmation();
    }

    if let Some(reader) = &mut app.restore_reader {
        let page = reader.height.max(1) as isize;
        match key.code {
            KeyCode::Left => reader.move_entry(-1),
            KeyCode::Right => reader.move_entry(1),
            KeyCode::Up => reader.scroll_by(-1),
            KeyCode::Down => reader.scroll_by(1),
            KeyCode::PageUp => reader.scroll_by(-page),
            KeyCode::PageDown => reader.scroll_by(page),
            KeyCode::Home => reader.scroll = 0,
            KeyCode::End => reader.scroll = usize::MAX,
            _ if quit_key.is_some() => app.close_restore_overlay(),
            _ => {}
        }
        return;
    }

    if app.restore_picker.is_some() {
        match key.code {
            KeyCode::Up => app.move_restore_picker(-1),
            KeyCode::Down => app.move_restore_picker(1),
            KeyCode::PageUp => app.move_restore_picker(-10),
            KeyCode::PageDown => app.move_restore_picker(10),
            KeyCode::Home => app.move_restore_picker(isize::MIN),
            KeyCode::End => app.move_restore_picker(isize::MAX),
            KeyCode::Enter if key.modifiers.is_empty() => app.accept_restore_picker(),
            KeyCode::Char('s' | 'S')
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
            {
                app.measure_restore_point();
            }
            KeyCode::Char('v' | 'V')
                if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() =>
            {
                app.preview_restore_round();
            }
            _ if quit_key.is_some() => app.close_restore_overlay(),
            _ => {}
        }
        return;
    }

    // The `/resume` modal is a full-screen overlay: it owns all keys while open.
    if app.resume_picker_open() {
        match key.code {
            KeyCode::Up => app.resume_picker_up(),
            KeyCode::Down => app.resume_picker_down(),
            KeyCode::Enter => app.resume_picker_accept(),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => app.resume_picker_cancel(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.resume_picker_cancel();
            }
            _ => {}
        }
        return;
    }

    if app.pending_approval.is_some() {
        // A decision fires only on an UNMODIFIED key (Shift allowed, for `Y`/`N`).
        // The approval keys `y`/`a`/`n` collide with composer chords —
        // Ctrl+A is cursor-home, Alt+Enter is newline, Ctrl+Y approves — and a
        // reflexive chord must never be read as "approve for the session"
        // against a security prompt. Navigation/scrolling stay live under any
        // modifier; they resolve nothing.
        let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
        // A decision needs a panel the user has actually seen AND had a moment
        // to register: drawn at least once (`approval_armed`), and on screen for
        // `APPROVAL_ARM_DELAY`. A key already in flight when the prompt pops —
        // the `y` in a steering message being typed as a tool call parks — lands
        // inside that window and is swallowed rather than resolving the prompt.
        let ready = app.approval_armed
            && app
                .approval_shown_at
                .is_some_and(|at| at.elapsed() >= crate::app::APPROVAL_ARM_DELAY);
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.handle_ctrl_c();
            }
            // Swallowed until the panel is ready; navigation and scrolling stay
            // live, because neither of them resolves anything.
            KeyCode::Char('y' | 'Y' | 'a' | 'A' | 'n' | 'N') | KeyCode::Enter | KeyCode::Esc
                if plain && !ready => {}
            KeyCode::Char('y' | 'Y') if plain => app.approve_pending_tool(),
            KeyCode::Char('a' | 'A') if plain => app.approve_pending_tool_for_session(),
            KeyCode::Char('n' | 'N') if plain => app.deny_pending_tool(),
            KeyCode::Esc if plain => app.deny_pending_tool(),
            KeyCode::Up => app.approval_focus_up(),
            KeyCode::Down => app.approval_focus_down(),
            KeyCode::Enter if plain => app.execute_focused_approval(),
            KeyCode::PageUp => app.scroll_approval_up(),
            KeyCode::PageDown => app.scroll_approval_down(),
            KeyCode::Home => app.scroll_approval_to_top(),
            // Pairs with Home, and with the overflow indicator that now tells
            // the user there is more below.
            KeyCode::End => app.scroll_approval_to_bottom(),
            _ => {}
        }
        return;
    }

    // The model picker reuses the completion menu's rendering, but it is a
    // two-step command rather than text completion. Let it own navigation and
    // acceptance while open; the composer cursor remains visible underneath.
    if app.model_picker_open() {
        match key.code {
            KeyCode::Up => app.completion_up(),
            KeyCode::Down => app.completion_down(),
            KeyCode::Enter => app.model_picker_accept_selection(),
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                app.model_picker_accept_selection();
            }
            KeyCode::Esc => app.model_picker_cancel(),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.model_picker_cancel();
            }
            _ => {}
        }
        return;
    }

    // Ctrl+R opens the history search, or steps it to the next older match.
    if matches!(key.code, KeyCode::Char('r') | KeyCode::Char('R'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        app.history_search_start();
        return;
    }
    // While the search is open it owns the typing keys; anything else keeps
    // the shown match and goes on to do its usual job.
    if app.history_search_open() {
        match key.code {
            KeyCode::Esc => {
                app.history_search_cancel();
                return;
            }
            KeyCode::Enter => {
                app.history_search_accept();
                return;
            }
            KeyCode::Backspace => {
                app.history_search_backspace();
                return;
            }
            KeyCode::Up => {
                app.history_search_older();
                return;
            }
            KeyCode::Char(value) if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                app.history_search_push(value);
                return;
            }
            _ => app.history_search_accept(),
        }
    }

    // Completion menu takes over navigation/accept keys while open; plain
    // characters and backspace fall through so typing keeps filtering.
    if app.completion_open() {
        match key.code {
            KeyCode::Up => {
                app.completion_up();
                return;
            }
            KeyCode::Down => {
                app.completion_down();
                return;
            }
            // A bare Tab accepts the completion, but Shift+Tab (delivered as
            // Tab+SHIFT on some terminals) must fall through to the
            // permission-mode cycle below rather than be swallowed here — so it
            // behaves the same as on terminals that send BackTab.
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                let _ = app.accept_completion();
                return;
            }
            // Plain Enter accepts+submits; Alt+Enter is a newline, so let it
            // fall through to the composer handler below instead of submitting.
            KeyCode::Enter if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
                if app.accept_completion() {
                    app.submit();
                }
                return;
            }
            _ => {}
        }
    }

    // Shift+Tab cycles permissions and can open or skip the YOLO confirmation.
    if shift_tab {
        // Dismiss the completion popup if open — cycling the mode is not a
        // completion action, and leaving the menu up over the input misleads.
        app.close_completion();
        app.cycle_permission_mode();
        return;
    }

    match key.code {
        KeyCode::Esc => app.handle_escape(),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => app.handle_ctrl_c(),
        // A terminal that handles the paste itself never sends us this key —
        // most of them do, and VS Code's integrated terminal swallows it even
        // with bracketed paste off, so an image-only clipboard there produces
        // no event at all. `Alt+V` below is the trigger that works regardless;
        // this arm stays for the terminals that do forward the key.
        KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            // Deliberately not a no-op: a Ctrl+V that *does* arrive is a
            // terminal asking us to read the clipboard, and an image is the
            // only thing bracketed paste cannot carry. With no image on the
            // clipboard the status line says so and the key stays harmless.
            app.paste_clipboard_image();
        }
        // The same request on a key no terminal binds. macOS is left out on
        // purpose: Option+V types `√` there, and its terminals forward Ctrl+V
        // as a key, so this arm would be a character taken away for nothing.
        #[cfg(not(target_os = "macos"))]
        KeyCode::Char('v' | 'V') if key.modifiers.contains(KeyModifiers::ALT) => {
            app.paste_clipboard_image();
        }
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => app.push_newline(),
        KeyCode::Enter => app.submit(),
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => app.push_newline(),
        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => app.history_prev(),
        KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => app.history_next(),
        // Readline-style editing.
        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.delete_word_back();
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.kill_to_line_start();
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.kill_to_line_end();
        }
        KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => app.cursor_home(),
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => app.cursor_end(),
        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => app.delete_word_back(),
        KeyCode::Backspace => app.backspace(),
        KeyCode::Delete => app.delete_forward(),
        // Word-wise cursor movement (Ctrl/Alt + ←→).
        KeyCode::Left
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            app.word_left();
        }
        KeyCode::Right
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            app.word_right();
        }
        KeyCode::Left => app.cursor_left(),
        KeyCode::Right => app.cursor_right(),
        KeyCode::Home => app.cursor_home(),
        KeyCode::End => app.cursor_end(),
        // Shift+↑/↓ (and PageUp/PageDown) scroll the transcript — laptop
        // friendly since the mouse is left for native selection/copy.
        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => app.scroll_up(),
        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => app.scroll_down(),
        KeyCode::PageUp => app.scroll_up(),
        KeyCode::PageDown => app.scroll_down(),
        // Plain ↑↓ serve the composer (cursor between lines, else history).
        KeyCode::Up => app.on_up(),
        KeyCode::Down => app.on_down(),
        // Only an unmodified (or Shift-only) character is composer input. An
        // unbound chord — Ctrl+L, Ctrl+R, Alt+d — otherwise fell through here
        // and inserted its bare letter into the prompt.
        KeyCode::Char(value) if key.modifiers.difference(KeyModifiers::SHIFT).is_empty() => {
            app.push_char(value)
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_burst_paste_detection_rules() {
        // Interior newline = pasted multi-line content, however short.
        assert!(burst_looks_like_paste("ab\ncd"));
        assert!(burst_looks_like_paste("a\nb\n"));
        // Implausibly long instant burst = paste even without newlines.
        assert!(burst_looks_like_paste("cargo test --workspace"));
        // Fast human typing: short text without trailing newline is not a
        // paste (it will replay as normal typed chars).
        assert!(!burst_looks_like_paste("hi"));
        // ★ Trailing newline with content = paste on Windows
        //   ("hi\n" / "好的\n" arriving as a zero-delay burst can only be a
        //    paste; a human would never type >1 textual key in zero delay.)
        assert!(burst_looks_like_paste("hi\n"));
        assert!(burst_looks_like_paste("好的\n"));
    }

    #[test]
    fn key_text_payload_maps_typed_keys_only() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

        assert_eq!(key_text_payload(&plain(KeyCode::Char('中'))), Some('中'));
        assert_eq!(key_text_payload(&plain(KeyCode::Enter)), Some('\n'));
        assert_eq!(key_text_payload(&plain(KeyCode::Tab)), Some('\t'));
        // Shift-typed uppercase is still text.
        assert_eq!(
            key_text_payload(&KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT)),
            Some('A')
        );
        // Shortcuts and navigation end a burst.
        assert_eq!(
            key_text_payload(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            None
        );
        assert_eq!(key_text_payload(&plain(KeyCode::Up)), None);
        assert_eq!(key_text_payload(&plain(KeyCode::Backspace)), None);
        assert_eq!(key_text_payload(&plain(KeyCode::F(2))), None);
    }

    /// A decision key that was already in the queue when the approval arrived
    /// must not resolve it.
    ///
    /// The run loop applies runtime events, may skip the frame, then reads
    /// whatever key is waiting — so a `y` typed as the first letter of a
    /// steering message could resolve a boundary prompt that had never been
    /// drawn. The user's evidence for this was their own composer text still
    /// sitting unsent while the write boundary had widened.
    #[tokio::test]
    async fn a_key_queued_before_the_panel_was_drawn_cannot_resolve_it() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let mut app = App::new();
        app.park_approval(deep_code_agent::ApprovalRequest {
            approval_id: deep_code_agent::ApprovalId::new(),
            authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_1".to_string(),
            tool_name: "mock_echo".to_string(),
            description: "echo".to_string(),
            arguments: serde_json::json!({}),
            risk_level: deep_code_agent::RiskLevel::Low,
            requires_sandbox: false,
            read_only: true,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        });

        // Nothing has been drawn: every decision key is inert.
        for code in [
            KeyCode::Char('y'),
            KeyCode::Char('n'),
            KeyCode::Char('a'),
            KeyCode::Enter,
            KeyCode::Esc,
        ] {
            handle_key(&mut app, plain(code));
            assert!(
                app.pending_approval.is_some(),
                "{code:?} resolved a panel the user has not seen"
            );
        }

        // Scrolling stays live — it cannot resolve anything, and a user who
        // needs to read past the fold before the panel arms must be able to.
        handle_key(&mut app, plain(KeyCode::PageDown));
        assert!(app.pending_approval.is_some());
        assert_eq!(app.approval_scroll_offset, 3, "PageDown still scrolls");
        handle_key(&mut app, plain(KeyCode::End));
        assert_eq!(
            app.approval_scroll_offset,
            usize::MAX,
            "End jumps to the bottom (the render layer clamps it to the last line)"
        );
        handle_key(&mut app, plain(KeyCode::Home));
        assert_eq!(app.approval_scroll_offset, 0);

        // Drawing the panel is what arms it (see `render_approval_panel`), and a
        // decision is accepted only after it has been on screen for the arm
        // delay — simulate that here so the panel is fully ready.
        app.approval_armed = true;
        app.approval_shown_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(2));
        handle_key(&mut app, plain(KeyCode::Char('y')));
        assert!(
            app.pending_approval.is_none(),
            "once the panel has been drawn and settled, y must approve as before"
        );
    }

    /// A modified key never resolves an armed approval panel. Ctrl+A is the
    /// composer's cursor-home, Alt+Enter its newline, Ctrl+Y a stray chord — a
    /// reflex on any of them used to record "approve for the session" / approve
    /// against a security prompt.
    #[tokio::test]
    async fn a_modified_key_never_resolves_an_armed_approval() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let park = |app: &mut App| {
            app.park_approval(deep_code_agent::ApprovalRequest {
                approval_id: deep_code_agent::ApprovalId::new(),
                authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
                network: false,
                call_id: "call_1".to_string(),
                tool_name: "mock_echo".to_string(),
                description: "echo".to_string(),
                arguments: serde_json::json!({}),
                risk_level: deep_code_agent::RiskLevel::Low,
                requires_sandbox: false,
                read_only: true,
                matched_rule: None,
                justification: None,
                resolved_target: None,
                preview: None,
                safety_notes: Vec::new(),
            });
            app.approval_armed = true;
            // Simulate the panel having been on screen past the arm delay, so
            // this test isolates the modifier gate, not the settle timer.
            app.approval_shown_at =
                Some(std::time::Instant::now() - std::time::Duration::from_secs(2));
        };

        for (code, modifiers) in [
            (KeyCode::Char('a'), KeyModifiers::CONTROL),
            (KeyCode::Char('y'), KeyModifiers::CONTROL),
            (KeyCode::Char('n'), KeyModifiers::ALT),
            (KeyCode::Char('a'), KeyModifiers::SUPER),
            (KeyCode::Enter, KeyModifiers::ALT),
            (KeyCode::Esc, KeyModifiers::CONTROL),
        ] {
            let mut app = App::new();
            park(&mut app);
            handle_key(&mut app, KeyEvent::new(code, modifiers));
            assert!(
                app.pending_approval.is_some(),
                "{code:?}+{modifiers:?} resolved a security prompt"
            );
        }

        // The unmodified (and Shift-only) keys still decide.
        let mut app = App::new();
        park(&mut app);
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert!(app.pending_approval.is_none(), "plain `a` still approves");
    }

    /// A decision key is swallowed while the panel is armed but has NOT been on
    /// screen for the arm delay yet — the burst-arrives-as-the-panel-pops case.
    #[test]
    fn a_decision_key_is_swallowed_until_the_panel_settles() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new();
        app.park_approval(deep_code_agent::ApprovalRequest {
            approval_id: deep_code_agent::ApprovalId::new(),
            authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_1".to_string(),
            tool_name: "mock_echo".to_string(),
            description: "echo".to_string(),
            arguments: serde_json::json!({}),
            risk_level: deep_code_agent::RiskLevel::Low,
            requires_sandbox: false,
            read_only: true,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        });
        // Drawn, but just now — inside the arm delay.
        app.approval_armed = true;
        app.approval_shown_at = Some(std::time::Instant::now());
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        );
        assert!(
            app.pending_approval.is_some(),
            "a key within the arm delay must not resolve the panel"
        );
    }

    /// End-to-end steering guard at the layer that actually shipped broken:
    /// real key presses routed through `handle_key` while a turn is streaming.
    /// The previous tests all assigned `app.input` directly, so they passed
    /// while typing mid-stream was silently discarded by `push_char`.
    #[test]
    fn typing_mid_stream_reaches_composer_and_enter_queues_it() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let mut app = App::new();
        app.is_streaming = true;

        for ch in "skip tests".chars() {
            handle_key(&mut app, plain(KeyCode::Char(ch)));
        }
        assert_eq!(
            app.input, "skip tests",
            "keys typed mid-stream must land in the composer"
        );

        handle_key(&mut app, plain(KeyCode::Enter));
        assert_eq!(
            app.steering_queue,
            [deep_code_agent::UserTurn::new("skip tests")],
            "Enter mid-stream queues the prompt as a follow-up"
        );
        assert!(app.input.is_empty(), "composer clears once queued");
        assert!(app.is_streaming, "queueing must not end the current turn");
    }

    /// Recall over an open menu, through real keys: `/c` opens the command
    /// menu, Ctrl+P (which the menu does not take, unlike ↑) recalls a prompt,
    /// Enter sends it. The menu used to stay open over the recalled prompt, and
    /// Enter applied it — ran `/clear`, its first entry — so what was recalled
    /// was never sent. Mid-stream, so Enter queues it instead of starting a turn.
    #[test]
    fn enter_sends_a_prompt_recalled_over_an_open_menu() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let mut app = App::new();
        app.remember_prompt("rerun the flaky test");
        app.is_streaming = true;
        for ch in "/c".chars() {
            handle_key(&mut app, plain(KeyCode::Char(ch)));
        }
        assert!(app.completion_open(), "sanity: /c opens the command menu");

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.input, "rerun the flaky test");
        handle_key(&mut app, plain(KeyCode::Enter));

        assert_eq!(
            app.steering_queue,
            [deep_code_agent::UserTurn::new("rerun the flaky test")],
            "Enter sent the recalled prompt, not the menu's `/clear`"
        );
    }

    /// ↑ walks back past a prompt that was a slash command. Recalling it closes
    /// the menu rather than recomputing one for it: a recalled `/help` would
    /// open the command menu, the menu takes ↑, and the walk would stop there.
    #[test]
    fn up_walks_past_a_recalled_slash_command() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);

        let mut app = App::new();
        app.remember_prompt("first");
        app.remember_prompt("/help");
        handle_key(&mut app, plain(KeyCode::Up));
        assert_eq!(app.input, "/help");
        handle_key(&mut app, plain(KeyCode::Up));
        assert_eq!(app.input, "first", "the menu took ↑");
    }

    // -----------------------------------------------------------------------
    // Clicks on the composer, through the same routing the terminal's events
    // take, on a frame actually drawn.
    // -----------------------------------------------------------------------

    use deep_code_agent::i18n::Lang;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn mouse(kind: MouseEventKind, col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// A press and a release on one cell; returns what a drag would have copied.
    fn click(app: &mut App, col: u16, row: u16) -> Option<String> {
        handle_mouse(
            app,
            mouse(MouseEventKind::Down(MouseButton::Left), col, row),
        );
        handle_mouse(app, mouse(MouseEventKind::Up(MouseButton::Left), col, row))
    }

    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) -> Option<String> {
        handle_mouse(
            app,
            mouse(MouseEventKind::Down(MouseButton::Left), from.0, from.1),
        );
        handle_mouse(
            app,
            mouse(MouseEventKind::Drag(MouseButton::Left), to.0, to.1),
        );
        handle_mouse(
            app,
            mouse(MouseEventKind::Up(MouseButton::Left), to.0, to.1),
        )
    }

    fn en_app(draft: &str) -> App {
        let mut app = App::new();
        app.lang = Lang::En;
        app.input = draft.to_string();
        app.input_cursor = app.input.chars().count();
        app
    }

    /// Draw the whole app; the screen as rows, and the caret the terminal was
    /// handed — the observable a person checks after clicking.
    fn draw(terminal: &mut Terminal<TestBackend>, app: &mut App) -> (Vec<String>, (u16, u16)) {
        terminal
            .draw(|frame| super::super::render::render(frame, app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..buffer.area.height)
            .map(|row| {
                (0..buffer.area.width)
                    .map(|col| buffer[(col, row)].symbol())
                    .collect()
            })
            .collect();
        let caret = terminal.get_cursor_position().unwrap();
        (rows, (caret.x, caret.y))
    }

    #[test]
    fn restored_round_reader_scrolls_original_entries_and_returns_to_the_draft() {
        use crate::app::{RestorePicker, RestoreReader};
        use deep_code_agent::{RestoreRound, SessionEntry};
        use std::sync::Arc;

        let mut app = en_app("unsent draft");
        app.restore_picker = Some(RestorePicker {
            rounds: vec![RestoreRound {
                round: 1,
                prompt: Some("original prompt".into()),
                image_count: 0,
                checkpoints: Vec::new(),
            }],
            selected: 0,
        });
        app.restore_reader = Some(RestoreReader {
            round: 1,
            entries: vec![
                Arc::new(SessionEntry::user("original prompt")),
                Arc::new(SessionEntry::assistant(
                    format!("{}last saved line", "long response\n\n".repeat(40)),
                    None,
                    Vec::new(),
                )),
            ],
            selected: 0,
            scroll: 0,
            height: 0,
            lines: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(rows.iter().any(|row| row.contains("original prompt")));
        handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        handle_key(&mut app, KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(rows.iter().any(|row| row.contains("last saved line")));

        let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        handle_key(&mut app, escape);
        assert!(app.restore_reader.is_none() && app.restore_picker.is_some());
        handle_key(&mut app, escape);
        assert!(!app.restore_overlay_open());
        assert_eq!(app.input, "unsent draft");
    }

    fn show_yolo_key_hint(terminal: &mut Terminal<TestBackend>, app: &mut App) -> Vec<String> {
        draw(terminal, app);
        app.yolo_confirmation.on_input_idle();
        let rows = draw(terminal, app).0;
        app.yolo_confirmation.on_input_idle();
        rows
    }

    fn press_yolo_key(
        app: &mut App,
        terminal: &Terminal<TestBackend>,
        keys: &mut YoloKeys,
        key: YoloKey,
    ) {
        let code = match key {
            YoloKey::F2 => KeyCode::F(2),
            YoloKey::F7 => KeyCode::F(7),
        };
        handle_yolo_key(
            app,
            terminal,
            keys,
            key,
            KeyEvent::new(code, KeyModifiers::NONE),
        );
    }

    #[test]
    fn yolo_needs_an_explicit_confirmation_and_a_complete_warning_while_streaming() {
        use deep_code_agent::PermissionMode;

        let mut app = en_app("");
        app.permission_mode.set(PermissionMode::AcceptEdits);
        app.sandbox_off = true;
        app.is_streaming = true;
        app.streaming_since = Some(std::time::Instant::now());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let shift_tab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        let mut keys = YoloKeys::new(false);

        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(rows.last().unwrap().contains("generating"));

        handle_key(&mut app, shift_tab);
        let (rows, _) = draw(&mut terminal, &mut app);
        let footer = rows.last().unwrap();
        assert!(footer.contains("[unsandboxed]"), "{footer}");
        assert!(
            footer.contains(app.tr(TextId::PermModeYoloWarning)),
            "{footer}"
        );
        assert!(!footer.contains("F2") && !footer.contains("F7"), "{footer}");

        // A poll can go idle before the key hint has been drawn.
        app.yolo_confirmation.on_input_idle();
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(!rows.last().unwrap().contains("F2"));
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);

        handle_key(&mut app, shift_tab);
        let rows = show_yolo_key_hint(&mut terminal, &mut app);
        assert!(
            rows.last()
                .unwrap()
                .contains(app.tr(TextId::PermModeYoloConfirm))
        );
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
        terminal.backend_mut().resize(41, 24);
        // F7 can arrive before the resize event and the next draw.
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
        let (rows, _) = draw(&mut terminal, &mut app);
        let footer = rows.last().unwrap();
        assert!(
            footer.contains(app.tr(TextId::PermModeYoloResize)),
            "{footer}"
        );
        assert!(!footer.contains("F2"), "{footer}");
        app.yolo_confirmation.on_input_idle();
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
        handle_key(&mut app, shift_tab);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
        handle_key(&mut app, shift_tab);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::Default);

        terminal.backend_mut().resize(80, 24);
        handle_key(&mut app, shift_tab);
        handle_key(&mut app, shift_tab);
        show_yolo_key_hint(&mut terminal, &mut app);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);

        // An unbracketed short paste replays as text keys.
        let pasted = "Yes";
        assert!(!burst_looks_like_paste(pasted));
        for ch in pasted.chars() {
            let modifiers = if ch.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            handle_key(&mut app, KeyEvent::new(KeyCode::Char(ch), modifiers));
        }
        assert_eq!(app.input, pasted);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);

        handle_key(&mut app, shift_tab);
        show_yolo_key_hint(&mut terminal, &mut app);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(
            rows.last()
                .unwrap()
                .contains(app.tr(TextId::PermModeYoloFinish))
        );
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::Yolo);
        assert!(app.is_streaming);
    }

    #[test]
    fn queued_input_from_the_hint_draw_requires_retrying_f2() {
        use deep_code_agent::PermissionMode;

        let mut app = en_app("");
        app.permission_mode.set(PermissionMode::AcceptEdits);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut keys = YoloKeys::new(false);
        app.cycle_permission_mode();
        draw(&mut terminal, &mut app);
        app.yolo_confirmation.on_input_idle();

        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(
            rows.last()
                .unwrap()
                .contains(app.tr(TextId::PermModeYoloConfirm))
        );
        // Output can block during that draw while both keys enter the queue.
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        let (rows, _) = draw(&mut terminal, &mut app);
        let footer = rows.last().unwrap();
        assert!(footer.contains(app.tr(TextId::PermModeYoloWarning)));
        assert!(!footer.contains("F2") && !footer.contains("F7"), "{footer}");
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);

        assert!(app.yolo_confirmation.on_input_idle());
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(
            rows.last()
                .unwrap()
                .contains(app.tr(TextId::PermModeYoloRetry))
        );
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(
            rows.last()
                .unwrap()
                .contains(app.tr(TextId::PermModeYoloFinish))
        );
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::Yolo);
    }

    #[test]
    fn yolo_focus_changes_cancel_the_attempt_and_refresh_held_keys() {
        use deep_code_agent::PermissionMode;

        let mut app = en_app("");
        app.permission_mode.set(PermissionMode::AcceptEdits);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut keys = YoloKeys::new(true);
        app.cycle_permission_mode();
        show_yolo_key_hint(&mut terminal, &mut app);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);

        keys.focus_changed(&mut app, [false; 2]);
        assert_eq!(app.yolo_confirmation, YoloConfirmation::Inactive);
        // F2 was released in the other window and F7 is down as focus returns.
        keys.focus_changed(&mut app, [false, true]);
        app.cycle_permission_mode();
        show_yolo_key_hint(&mut terminal, &mut app);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
        handle_yolo_key(
            &mut app,
            &terminal,
            &mut keys,
            YoloKey::F7,
            KeyEvent::new_with_kind(KeyCode::F(7), KeyModifiers::NONE, KeyEventKind::Release),
        );
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::Yolo);
    }

    #[test]
    fn a_held_key_from_before_the_yolo_prompt_cannot_enable_yolo() {
        use deep_code_agent::PermissionMode;

        for reports_releases in [false, true] {
            let mut app = en_app("");
            app.permission_mode.set(PermissionMode::AcceptEdits);
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            let mut keys = YoloKeys::new(reports_releases);
            press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
            app.cycle_permission_mode();
            show_yolo_key_hint(&mut terminal, &mut app);

            press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
            press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
            assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
            if reports_releases {
                assert!(matches!(
                    app.yolo_confirmation,
                    YoloConfirmation::Ready {
                        step: crate::app::YoloStep::Start,
                        ..
                    }
                ));
                handle_yolo_key(
                    &mut app,
                    &terminal,
                    &mut keys,
                    YoloKey::F2,
                    KeyEvent::new_with_kind(
                        KeyCode::F(2),
                        KeyModifiers::NONE,
                        KeyEventKind::Release,
                    ),
                );
                press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
            }
            press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
            assert_eq!(app.runtime.permission_mode(), PermissionMode::Yolo);
        }
    }

    #[test]
    fn yolo_prompt_uses_its_own_row_in_a_split_pane() {
        use deep_code_agent::PermissionMode;

        for (sandbox_off, badges) in [
            (false, "[accept-edits]"),
            (true, "[accept-edits] [unsandboxed]"),
        ] {
            let mut app = en_app("");
            app.permission_mode.set(PermissionMode::AcceptEdits);
            app.sandbox_off = sandbox_off;
            let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
            let mut keys = YoloKeys::new(false);
            app.cycle_permission_mode();

            let rows = show_yolo_key_hint(&mut terminal, &mut app);
            assert_eq!(rows[22].trim_end(), badges);
            assert_eq!(
                rows[23].trim_end(),
                format!(
                    "{}{}",
                    app.tr(TextId::PermModeYoloWarning),
                    app.tr(TextId::PermModeYoloConfirm)
                )
            );
            press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);
            let (rows, _) = draw(&mut terminal, &mut app);
            assert!(
                rows[23]
                    .trim_end()
                    .ends_with(app.tr(TextId::PermModeYoloFinish))
            );
            press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
            assert_eq!(app.runtime.permission_mode(), PermissionMode::Yolo);
        }
    }

    #[test]
    fn narrow_yolo_footer_shows_the_resize_hint_and_both_badges() {
        use deep_code_agent::PermissionMode;

        let mut app = en_app("");
        app.permission_mode.set(PermissionMode::AcceptEdits);
        app.sandbox_off = true;
        let mut terminal = Terminal::new(TestBackend::new(27, 24)).unwrap();
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );

        let (rows, _) = draw(&mut terminal, &mut app);
        assert_eq!(rows[21].trim_end(), "[accept-edits]");
        assert_eq!(rows[22].trim_end(), "[unsandboxed]");
        assert_eq!(rows[23].trim_end(), app.tr(TextId::PermModeYoloResize));

        app.yolo_confirmation.on_input_idle();
        press_yolo_key(&mut app, &terminal, &mut YoloKeys::new(false), YoloKey::F2);
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
    }

    #[tokio::test]
    async fn yolo_confirmation_key_cannot_approve_a_replacement_write_root_prompt() {
        use deep_code_agent::{
            ApprovalAuthority, ApprovalId, ApprovalRequest, PermissionMode,
            REQUEST_WRITE_ROOT_TOOL, RiskLevel,
        };

        let mut app = en_app("");
        app.permission_mode.set(PermissionMode::AcceptEdits);
        app.is_streaming = true;
        app.streaming_since = Some(std::time::Instant::now());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        );
        let mut keys = YoloKeys::new(false);
        let rows = show_yolo_key_hint(&mut terminal, &mut app);
        assert!(
            rows.last()
                .unwrap()
                .contains(app.tr(TextId::PermModeYoloConfirm))
        );
        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F2);

        let approval_id = ApprovalId::new();
        let target = "/tmp/requested-root";
        app.park_approval(ApprovalRequest {
            approval_id: approval_id.clone(),
            authority: ApprovalAuthority::HumanOnly,
            network: false,
            call_id: "call_root".to_string(),
            tool_name: REQUEST_WRITE_ROOT_TOOL.to_string(),
            description: "Request write access".to_string(),
            arguments: serde_json::json!({ "path": target }),
            risk_level: RiskLevel::High,
            requires_sandbox: false,
            read_only: false,
            matched_rule: None,
            justification: Some("Write build output".to_string()),
            resolved_target: Some(target.to_string()),
            preview: None,
            safety_notes: Vec::new(),
        });
        draw(&mut terminal, &mut app);
        assert!(app.approval_armed);
        app.approval_shown_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(2));

        press_yolo_key(&mut app, &terminal, &mut keys, YoloKey::F7);
        assert_eq!(
            app.pending_approval
                .as_ref()
                .map(|request| &request.approval_id),
            Some(&approval_id)
        );
        assert_eq!(app.runtime.permission_mode(), PermissionMode::AcceptEdits);
    }

    /// The cell a glyph was drawn in (the left one, for a wide glyph). The
    /// markers are glyphs no chrome draws — Greek, a rare ideograph — so the
    /// search cannot be satisfied by the welcome card or the status line.
    fn cell_of(terminal: &Terminal<TestBackend>, glyph: &str) -> (u16, u16) {
        let buffer = terminal.backend().buffer();
        for row in 0..buffer.area.height {
            for col in 0..buffer.area.width {
                if buffer[(col, row)].symbol() == glyph {
                    return (col, row);
                }
            }
        }
        panic!("{glyph:?} is not on screen");
    }

    /// A click on the composer's text moves the caret to the click — and the
    /// caret is then drawn in the cell that was clicked.
    #[test]
    fn a_click_on_the_composer_puts_the_caret_there() {
        // (draft, glyph clicked, which of its cells, caret index, glyph the
        // caret must then be drawn on)
        let wrapped = format!("{}bbΞ", "a".repeat(38));
        let cases: [(&str, &str, u16, usize, &str); 5] = [
            ("alpha Ψ beta", "Ψ", 0, 6, "Ψ"),
            ("左龘右", "龘", 0, 1, "龘"),
            // The right half of a wide glyph is the position after it.
            ("左龘右", "龘", 1, 2, "右"),
            // 38 columns of text at width 40: Ξ is on the second row.
            (&wrapped, "Ξ", 0, 40, "Ξ"),
            ("first\nsecond Ω", "Ω", 0, 13, "Ω"),
        ];
        for (draft, glyph, cell, want, caret_on) in cases {
            let mut app = en_app(draft);
            let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
            draw(&mut terminal, &mut app);
            let (x, y) = cell_of(&terminal, glyph);

            assert_eq!(click(&mut app, x + cell, y), None, "a click copies nothing");
            assert_eq!(app.input_cursor, want, "{draft:?}: cell {cell} of {glyph}");
            let (_, caret) = draw(&mut terminal, &mut app);
            assert_eq!(caret, cell_of(&terminal, caret_on), "{draft:?}");
        }
    }

    /// A click beside the text: on the `› ` gutter it is the start of that row,
    /// right of a line it is the end of that line.
    #[test]
    fn a_click_beside_the_composer_text_takes_the_end_of_its_row() {
        let mut app = en_app(&format!("{}bbΞ", "a".repeat(38)));
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        draw(&mut terminal, &mut app);
        let (_, second_row) = cell_of(&terminal, "Ξ");
        click(&mut app, 0, second_row);
        assert_eq!(app.input_cursor, 38, "the gutter of the second row");
        let (_, caret) = draw(&mut terminal, &mut app);
        assert_eq!(caret, (2, second_row));

        let mut app = en_app("Ψ short\nsecond line");
        draw(&mut terminal, &mut app);
        let (_, first_row) = cell_of(&terminal, "Ψ");
        click(&mut app, 30, first_row);
        assert_eq!(app.input_cursor, 7, "right of the first line: its end");
        let (_, caret) = draw(&mut terminal, &mut app);
        assert_eq!(caret, (2 + 7, first_row));

        // The rules above and below the text are not text.
        app.input_cursor = 3;
        click(&mut app, 4, first_row - 1);
        click(&mut app, 4, first_row + 2);
        assert_eq!(app.input_cursor, 3, "a click on the composer's border");
    }

    /// A press on the composer ends the transcript's gesture too. Left in place,
    /// the selection a previous drag made was still there when this click's
    /// release arrived, and the release copied it again.
    #[test]
    fn a_click_on_the_composer_drops_a_transcript_selection() {
        let mut app = en_app("Ξ draft");
        app.history.push(crate::history::HistoryCell::user(
            "ΨΨ some transcript text ΩΩ",
        ));
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        draw(&mut terminal, &mut app);
        let copied = drag(&mut app, cell_of(&terminal, "Ψ"), cell_of(&terminal, "Ω"));
        assert!(
            copied.is_some(),
            "sanity: the drag selected transcript text"
        );

        let (x, y) = cell_of(&terminal, "Ξ");
        assert_eq!(
            click(&mut app, x, y),
            None,
            "the old selection copied again"
        );
        assert!(app.selection.is_none());
        assert_eq!(app.input_cursor, 0);
    }

    /// In a draft taller than the composer, a click on a row of the window must
    /// not scroll it: the text under the pointer stays where it was. The window
    /// used to be re-derived from the caret, pinning it to the bottom row, so
    /// the clicked row slid down out from under the click.
    #[test]
    fn a_click_in_a_scrolled_draft_does_not_move_the_text_under_the_pointer() {
        // Twelve rows of 38, one letter each, and a part-filled last row.
        let letters = "ΑΒΓΔΕΖΗΘΙΚΛΜ";
        let mut draft: String = letters
            .chars()
            .map(|ch| ch.to_string().repeat(38))
            .collect();
        draft.push('Ψ');
        let mut app = en_app(&draft);
        let mut terminal = Terminal::new(TestBackend::new(40, 24)).unwrap();
        let (before, _) = draw(&mut terminal, &mut app);
        // Six rows show, the caret's (Ψ) last: Θ is the top one.
        let (x, y) = cell_of(&terminal, "Θ");
        assert!(
            !before.iter().any(|row| row.contains('Η')),
            "the row above the window is hidden"
        );

        click(&mut app, x + 5, y);
        assert_eq!(app.input_cursor, 7 * 38 + 5);
        let (after, caret) = draw(&mut terminal, &mut app);
        assert_eq!(after, before, "the window moved under the click");
        assert_eq!(caret, (x + 5, y));
    }

    /// A wide glyph that does not fit the end of a row starts the next one,
    /// leaving a blank cell behind — an everyday shape in Chinese text. A click
    /// on that glyph is the position before it, and the caret has to be drawn
    /// on it: it used to be drawn in the blank cell at the end of the row
    /// above, and when that row was scrolled out of the window, the window
    /// followed it up.
    #[test]
    fn a_click_on_a_glyph_that_wrapped_for_lack_of_room_draws_the_caret_on_it() {
        // 37 of the 38 text columns, then a wide glyph that needs two.
        let mut app = en_app(&format!("{}龘Ξ", "a".repeat(37)));
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        draw(&mut terminal, &mut app);
        let glyph = cell_of(&terminal, "龘");
        click(&mut app, glyph.0, glyph.1);
        assert_eq!(app.input_cursor, 37);
        let (_, caret) = draw(&mut terminal, &mut app);
        assert_eq!(caret, glyph, "the caret is drawn on the glyph clicked");

        // Every row opens with such a glyph; the window shows the last six.
        let wide = "一二三四五六七八九十百千";
        let mut draft: String = wide
            .chars()
            .map(|ch| format!("{ch}{}", "a".repeat(35)))
            .collect();
        draft.push_str("\nΨ");
        let mut app = en_app(&draft);
        let (before, _) = draw(&mut terminal, &mut app);
        let top = cell_of(&terminal, "八");
        assert!(
            !before.iter().any(|row| row.contains('七')),
            "八 opens the window"
        );
        click(&mut app, top.0, top.1);
        assert_eq!(app.input_cursor, 7 * 36);
        let (after, caret) = draw(&mut terminal, &mut app);
        assert_eq!(after, before, "the window moved under the click");
        assert_eq!(caret, top);
    }

    /// The completion menu's frame lays the composer out on its own path, and
    /// a click there must land the same way.
    #[test]
    fn a_click_lands_in_the_composer_while_the_completion_menu_is_open() {
        let mut app = en_app("");
        for ch in "/re".chars() {
            app.push_char(ch);
        }
        assert!(app.completion_open(), "sanity: `/re` opens the menu");
        let mut terminal = Terminal::new(TestBackend::new(60, 30)).unwrap();
        draw(&mut terminal, &mut app);
        let composer = app.composer.clone().expect("the composer takes clicks");
        click(&mut app, composer.text_x + 1, composer.y);
        assert_eq!(app.input_cursor, 1, "between / and r");
        let (_, caret) = draw(&mut terminal, &mut app);
        assert_eq!(caret, (composer.text_x + 1, composer.y));
    }

    /// A click on a chip lands beside it, never in it. An image chip and a
    /// paste chip are found by their exact text, so a character typed inside
    /// one drops the picture, or sends the placeholder instead of the paste.
    #[test]
    fn a_click_on_a_chip_lands_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("shot.png");
        std::fs::write(
            &png,
            [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3],
        )
        .unwrap();
        let mut app = en_app("");
        for ch in "see ".chars() {
            app.push_char(ch);
        }
        assert!(app.attach_image(png));
        for ch in " and ".chars() {
            app.push_char(ch);
        }
        app.paste_str("one\ntwo".to_string());
        let image = app.attached_images[0].chip.clone();
        let paste = app.pasted_blocks[0].0.clone();
        let image_start = 4;
        let image_end = image_start + image.chars().count();
        let paste_start = image_end + 5;
        let paste_end = paste_start + paste.chars().count();
        assert_eq!(app.input, format!("see {image} and {paste}"));

        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        // ASCII on one row: the char at index `i` is drawn at `text_x + i`.
        let at = |app: &App, index: usize| {
            let composer = app.composer.as_ref().expect("the composer takes clicks");
            (composer.text_x + index as u16, composer.y)
        };
        for (index, want) in [
            (image_start + 1, image_start),
            (image_end - 1, image_end),
            (paste_start + 2, paste_start),
            (paste_end - 3, paste_end),
        ] {
            draw(&mut terminal, &mut app);
            let (x, y) = at(&app, index);
            click(&mut app, x, y);
            assert_eq!(app.input_cursor, want, "click on index {index}");
        }

        // Typing where the click left the caret keeps both chips whole.
        app.input_cursor = image_end;
        app.push_char('!');
        assert!(app.input.contains(&image) && app.input.contains(&paste));
        assert_eq!(app.attached_images.len(), 1, "the image is still attached");
        assert!(app.expand_pasted(&app.input).contains("one\ntwo"));
    }

    /// Under an approval panel the composer is drawn but takes no input — its
    /// keys are y/a/n — so it takes no click either.
    #[test]
    fn the_composer_takes_no_click_under_an_approval_panel() {
        let mut app = en_app("draft text");
        app.park_approval(deep_code_agent::ApprovalRequest {
            approval_id: deep_code_agent::ApprovalId::new(),
            authority: deep_code_agent::ApprovalAuthority::AutomaticAllowed,
            network: false,
            call_id: "call_1".to_string(),
            tool_name: "mock_echo".to_string(),
            description: "echo".to_string(),
            arguments: serde_json::json!({}),
            risk_level: deep_code_agent::RiskLevel::Low,
            requires_sandbox: false,
            read_only: true,
            matched_rule: None,
            justification: None,
            resolved_target: None,
            preview: None,
            safety_notes: Vec::new(),
        });
        let mut terminal = Terminal::new(TestBackend::new(60, 30)).unwrap();
        let (rows, _) = draw(&mut terminal, &mut app);
        let y = rows
            .iter()
            .position(|row| row.contains("draft text"))
            .expect("the composer is still drawn") as u16;
        // Checked after every click: the last cell is right of the text, where
        // a click that did land would put the caret back at the end.
        for x in 0..60 {
            click(&mut app, x, y);
            assert_eq!(
                app.input_cursor, 10,
                "a click at column {x} moved the caret"
            );
        }
        assert!(app.pending_approval.is_some());
    }

    /// A frame drawn before the latest edit says nothing about where the text
    /// is now (redraws are rate-limited, so a click can arrive in between).
    /// Such a click is dropped; the next frame takes it.
    #[test]
    fn a_click_on_a_frame_older_than_the_draft_is_dropped() {
        let mut app = en_app("Ψabc");
        let mut terminal = Terminal::new(TestBackend::new(40, 16)).unwrap();
        draw(&mut terminal, &mut app);
        let (x, y) = cell_of(&terminal, "Ψ");

        app.push_char('d');
        click(&mut app, x, y);
        assert_eq!(
            app.input_cursor, 5,
            "the click was on a frame without the d"
        );

        draw(&mut terminal, &mut app);
        click(&mut app, x, y);
        assert_eq!(app.input_cursor, 0);
    }

    /// The `/resume` overlay covers everything, but the transcript's snapshot
    /// from the last frame under it survived: the same drag that selects and
    /// copies text with the overlay closed copied the hidden transcript with it
    /// open, and the wheel scrolled what nobody could see.
    #[test]
    fn the_mouse_does_nothing_under_the_resume_picker() {
        use deep_code_agent::{SessionEntry, SessionRecord};

        let mut app = en_app("");
        app.history
            .push(crate::history::HistoryCell::user("ΨΨ hidden transcript ΩΩ"));
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        draw(&mut terminal, &mut app);
        let from = cell_of(&terminal, "Ψ");
        let to = cell_of(&terminal, "Ω");
        let copied = drag(&mut app, from, to);
        assert!(
            copied
                .as_deref()
                .is_some_and(|text| text.contains("hidden")),
            "sanity: with the overlay closed this drag copies {copied:?}"
        );

        let mut record = SessionRecord::new(std::path::PathBuf::from("/tmp/ws"), "system");
        record.entries = vec![
            std::sync::Arc::new(SessionEntry::system("system")),
            std::sync::Arc::new(SessionEntry::user("earlier")),
        ];
        // What `open_resume_picker` does on the way in.
        app.clear_selection();
        app.resume_picker = Some(crate::app::ResumePicker {
            sessions: vec![record],
            selected: 0,
        });
        draw(&mut terminal, &mut app);
        assert_eq!(
            drag(&mut app, from, to),
            None,
            "copied the hidden transcript"
        );
        assert!(app.selection.is_none());
        let scrolled = app.scroll_offset;
        handle_mouse(&mut app, mouse(MouseEventKind::ScrollUp, from.0, from.1));
        assert_eq!(
            app.scroll_offset, scrolled,
            "scrolled the hidden transcript"
        );
    }

    #[test]
    fn submitting_a_wrapped_find_keeps_the_match_when_the_transcript_reappears() {
        let mut app = en_app("");
        app.history.clear();
        app.history.push(crate::history::HistoryCell::Assistant {
            text: "Earlier reply\nlocate this reply\nLatest reply\n\n\n\n".to_string(),
        });
        let mut terminal = Terminal::new(TestBackend::new(24, 3)).unwrap();
        let (rows, _) = draw(&mut terminal, &mut app);
        assert_eq!(rows[0].trim(), "Latest reply");

        for ch in "/find locate this reply".chars() {
            handle_key(&mut app, KeyEvent::from(KeyCode::Char(ch)));
        }
        draw(&mut terminal, &mut app);
        let hidden = app.transcript.as_ref().unwrap();
        assert_eq!(hidden.height, 0);
        assert!(hidden.lines.last().is_some_and(|line| line.is_empty()));

        handle_key(&mut app, KeyEvent::from(KeyCode::Enter));
        let (rows, _) = draw(&mut terminal, &mut app);
        let visible = app.transcript.as_ref().unwrap();
        assert_eq!(visible.height, 1);
        assert_eq!(rows[usize::from(visible.y)].trim(), "locate this reply");
    }

    /// Ctrl+R opens the search over the draft; Esc closes it with the draft
    /// back; a key the search does not own keeps the match and still does its
    /// own job.
    #[test]
    fn ctrl_r_opens_the_history_search_and_other_keys_leave_it() {
        let mut app = en_app("draft");
        app.prompt_history.push(crate::app::HistoryPrompt {
            text: "earlier prompt".to_string(),
            ..Default::default()
        });
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        assert!(app.history_search_open());
        assert_eq!(app.input, "earlier prompt");
        handle_key(&mut app, KeyEvent::from(KeyCode::Esc));
        assert!(!app.history_search_open());
        assert_eq!(app.input, "draft");

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
        );
        assert!(!app.history_search_open(), "Ctrl+A leaves the search");
        assert_eq!(app.input, "earlier prompt");
        assert_eq!(app.input_cursor, 0, "and still moves to the line start");
    }

    #[test]
    fn a_batched_ime_commit_goes_to_the_history_query() {
        let mut app = en_app("draft");
        let commit = "汉字".repeat(PASTE_BURST_MIN_CHARS);
        let recalled = format!("earlier prompt {commit}");
        app.prompt_history.push(crate::app::HistoryPrompt {
            text: recalled.clone(),
            ..Default::default()
        });
        app.history_search_start();

        assert!(burst_looks_like_paste(&commit));
        handle_paste(&mut app, commit.clone());
        assert_eq!(app.history_search_status().unwrap().1, commit);
        assert_eq!(app.input, recalled);
    }

    #[test]
    fn multiline_paste_matches_saved_history_across_line_endings() {
        for pasted in ["你好\n世界", "你好\r\n世界", "你好\r世界"] {
            let mut app = en_app("earlier prompt ");
            app.paste_str(pasted.to_string());
            let saved = app.expand_pasted(&app.input);
            assert_eq!(saved, "earlier prompt 你好\n世界", "{pasted:?}");
            app.remember_prompt(&saved);
            let spaced = "newer prompt 你好 世界";
            app.remember_prompt(spaced);

            app.history_search_start();
            assert_eq!(app.input, spaced);
            handle_paste(&mut app, pasted.to_string());
            assert_eq!(app.history_search_status().unwrap().1, "你好\n世界");
            assert_eq!(app.input, saved, "{pasted:?}");
            assert_eq!(app.history_search_display(80).unwrap().1, "你好↵世界");
            assert_eq!(app.history_search_display(8).unwrap().1, "…↵世界");

            app.history_search_cancel();
            app.history_search_start();
            handle_paste(&mut app, "你好 世界".to_string());
            assert_eq!(app.history_search_display(80).unwrap().1, "你好 世界");
            assert_eq!(app.input, spaced);
        }
    }

    #[test]
    fn history_search_paste_displays_tabs_and_matches_original_whitespace() {
        let mut app = en_app("draft");
        let tabbed = "earlier prompt foo\tbar";
        let spaced = "newer prompt foo bar";
        app.remember_prompt(tabbed);
        app.remember_prompt(spaced);

        for (query, visible, clipped, recalled) in [
            ("foo\tbar", "foo⇥bar", "…⇥bar", tabbed),
            ("foo bar", "foo bar", "… bar", spaced),
        ] {
            app.history_search_start();
            handle_paste(&mut app, query.to_string());
            assert_eq!(app.history_search_status().unwrap().1, query);
            assert_eq!(app.history_search_display(80).unwrap().1, visible);
            assert_eq!(app.history_search_display(7).unwrap().1, clipped);
            assert_eq!(app.input, recalled);
            app.history_search_cancel();
        }
    }

    /// With a turn's error on the status row, the quit warning still shows
    /// before the second press quits: the row draws an error in place of the
    /// status, and arming used to leave the error there.
    #[test]
    fn the_quit_warning_is_drawn_even_after_an_error() {
        let esc = KeyEvent::from(KeyCode::Esc);
        let mut terminal = Terminal::new(TestBackend::new(120, 16)).unwrap();
        let mut app = en_app("");
        app.error = Some("API error 500: upstream timeout".to_string());
        handle_key(&mut app, esc);
        let (rows, _) = draw(&mut terminal, &mut app);
        assert!(
            rows.iter()
                .any(|row| row.contains("Press Esc again to quit")),
            "{rows:#?}"
        );
        handle_key(&mut app, esc);
        assert!(app.should_quit);
    }

    /// Only a second consecutive press of the key that armed the quit quits:
    /// any other key in between — the other quit key included — disarms it.
    #[test]
    fn another_key_between_the_two_quit_presses_disarms_the_quit() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let esc = KeyEvent::from(KeyCode::Esc);
        for (first, between) in [
            (esc, KeyEvent::from(KeyCode::Left)),
            (ctrl_c, KeyEvent::from(KeyCode::Left)),
            (esc, ctrl_c),
            (ctrl_c, esc),
        ] {
            let mut app = en_app("");
            handle_key(&mut app, first);
            handle_key(&mut app, between);
            handle_key(&mut app, first);
            assert!(!app.should_quit, "{first:?} then {between:?}");
            handle_key(&mut app, first);
            assert!(app.should_quit, "{first:?} twice in a row");
        }
    }
}
