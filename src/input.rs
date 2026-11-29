//! 端末入力 (crossterm) と画面出力、およびテスト用のスクリプト I/O。

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{self, Clear, ClearType};

use crate::display::{self, Frame};
use crate::editor::{Editor, EditorIo};
use crate::keycode::{code, ctl, meta, metac_ctl, spec, Ckey, DEL};

/// crossterm の Resize イベント受領フラグ。
static RESIZE_PENDING: AtomicBool = AtomicBool::new(false);

/// リサイズ通知用の疑似キー (編集ループが無視する)。
pub const RESIZE_KEY: Ckey = 0x0E00_0000;
/// ブラケットペースト通知用の疑似キー (中身は `TerminalIo` のキューから取る)。
pub const PASTE_KEY: Ckey = 0x0F00_0000;

pub struct TerminalIo {
    keys: Mutex<VecDeque<Ckey>>,
    pastes: Mutex<VecDeque<Vec<u8>>>,
}

impl Default for TerminalIo {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalIo {
    pub fn new() -> Self {
        TerminalIo {
            keys: Mutex::new(VecDeque::new()),
            pastes: Mutex::new(VecDeque::new()),
        }
    }

    fn pop_paste(&self) -> Option<Vec<u8>> {
        self.pastes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    #[allow(clippy::redundant_guards)]
    fn next_key(&self) -> Ckey {
        if let Some(queued) = self
            .keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
        {
            return queued;
        }
        loop {
            if RESIZE_PENDING.load(Ordering::Relaxed) {
                return RESIZE_KEY;
            }
            if !event::poll(std::time::Duration::from_millis(50)).unwrap_or(false) {
                if RESIZE_PENDING.load(Ordering::Relaxed) {
                    return RESIZE_KEY;
                }
                continue;
            }
            match event::read() {
                Ok(Event::Key(KeyEvent {
                    code: KeyCode::Char(ch),
                    modifiers,
                    kind,
                    ..
                })) if kind != KeyEventKind::Release
                    && !modifiers.contains(KeyModifiers::CONTROL)
                    && !modifiers.contains(KeyModifiers::ALT)
                    && !ch.is_ascii() =>
                {
                    let mut buf = [0u8; 4];
                    let bytes = ch.encode_utf8(&mut buf).as_bytes().to_vec();
                    let mut q = self.keys.lock().unwrap_or_else(|e| e.into_inner());
                    for &b in bytes.iter().skip(1) {
                        q.push_back(b as Ckey);
                    }
                    return bytes[0] as Ckey;
                }
                Ok(Event::Key(KeyEvent {
                    code,
                    modifiers,
                    kind,
                    ..
                })) if kind != KeyEventKind::Release => {
                    return map_key(code, modifiers);
                }
                Ok(Event::Key(KeyEvent { code, .. })) if code == KeyCode::Null => {}
                // ブラケットペースト: 内容をキューに積み、擬似キーで通知する。
                Ok(Event::Paste(s)) => {
                    self.pastes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_back(s.into_bytes());
                    return PASTE_KEY;
                }
                // ホイールとボタンを擬似キーへ変換する (中ボタン・移動は捨てる)。
                Ok(Event::Mouse(m)) => {
                    if let Some(w) = map_mouse(m.kind, m.column, m.row) {
                        return w;
                    }
                }
                Ok(Event::Resize(_, _)) => {
                    RESIZE_PENDING.store(true, Ordering::Relaxed);
                }
                Err(_) => return ctl(b'G'),
                _ => {}
            }
        }
    }
    /// プロンプトの共通実装。esc_accept が真なら ESC も確定キーとして扱う。
    fn prompt_inner(
        &mut self,
        prompt: &str,
        default: Option<&str>,
        esc_accept: bool,
    ) -> Option<String> {
        // 入力は UTF-8 バイト列として蓄積し、表示時だけ無害化する。
        // 1 バイトずつ char に変換すると日本語入力が C1 制御文字化する。
        let mut buf: Vec<u8> = Vec::new();
        if let Some(d) = default {
            buf.extend_from_slice(d.as_bytes());
        }
        let mut out = io::stdout();
        let _ = crossterm::execute!(out, Show);
        loop {
            let shown =
                display::sanitize_terminal(&format!("{}{}", prompt, String::from_utf8_lossy(&buf)));
            let _ = crossterm::queue!(
                out,
                MoveTo(
                    0,
                    terminal::size().map_or(24, |(_, r)| r).saturating_sub(1) as u16
                ),
                Print(shown),
                Clear(ClearType::UntilNewLine)
            );
            let _ = out.flush();
            let k = self.next_key();
            // マウス (ホイール/ボタン) をプロンプトへの文字入力に使わない。
            if crate::keycode::is_mouse(k) {
                continue;
            }
            // ブラケットペーストはそのまま文字列として追加する。
            if k == PASTE_KEY {
                if let Some(text) = self.pop_paste() {
                    buf.extend_from_slice(&text);
                }
                continue;
            }
            if k == ctl(b'G') {
                return None;
            }
            // 検索・置換のキーワード入力は ESC のみで確定する (改行は確定しない)。
            // ESC 前置のメタキーは next_key が別のキーとして返すので、ここには来ない。
            let accepted = if esc_accept {
                k == ctl(b'[')
            } else {
                k == ctl(b'M') || k == b'\r' as Ckey || k == b'\n' as Ckey
            };
            if accepted {
                break;
            }
            // ESC 確定モードでは改行を無視する (文字として挿入しない)。
            if esc_accept && (k == ctl(b'M') || k == b'\r' as Ckey || k == b'\n' as Ckey) {
                continue;
            }
            if k == ctl(b'H') || k == 8 || k == 127 {
                pop_utf8_char(&mut buf);
                continue;
            }
            let c = code(k);
            if c >= 0x20 {
                // code() は u8。生の UTF-8 バイトをそのまま積む。
                buf.push(c);
            }
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// バッファ末尾の UTF-8 文字 1 つを削除する。
fn pop_utf8_char(buf: &mut Vec<u8>) {
    if let Ok(s) = std::str::from_utf8(buf) {
        if let Some(ch) = s.chars().next_back() {
            let n = ch.len_utf8();
            buf.truncate(buf.len().saturating_sub(n));
            return;
        }
    }
    buf.pop();
}

/// crossterm のキーを C 版のキーコードへ変換する (ebind.H_ の割当てに合わせる)。
pub fn map_key(code: KeyCode, modifiers: KeyModifiers) -> Ckey {
    let meta_mod = modifiers.contains(KeyModifiers::ALT);
    let ctrl_mod = modifiers.contains(KeyModifiers::CONTROL);
    let base = match code {
        KeyCode::Char(c) if ctrl_mod => ctl(c as u8),
        KeyCode::Char(c) if meta_mod => meta(c as u8),
        KeyCode::Char(c) if c.is_ascii() => c as u8 as Ckey,
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf);
            buf[0] as Ckey
        }
        KeyCode::Enter => ctl(b'M'),
        KeyCode::Tab => ctl(b'I'),
        KeyCode::Backspace => ctl(b'H'),
        KeyCode::Delete => DEL as Ckey,
        KeyCode::Esc => ctl(b'['),
        KeyCode::Up => spec(meta(b'A') as u8),
        KeyCode::Down => spec(meta(b'B') as u8),
        KeyCode::Right => spec(meta(b'C') as u8),
        KeyCode::Left => spec(meta(b'D') as u8),
        KeyCode::PageUp => metac_ctl(b'V'),
        KeyCode::PageDown => metac_ctl(b'Z'),
        KeyCode::Home => meta(b'<'),
        KeyCode::End => meta(b'>'),
        KeyCode::F(n) if n <= 12 => spec(b'0' + n),
        _ => 0,
    };
    if meta_mod && !matches!(code, KeyCode::Char(_)) {
        base | crate::keycode::META
    } else {
        base
    }
}

/// crossterm のマウスイベントを疑似キーへ変換する。
///
/// 使うのはホイール (上下左右)、左・中・右ボタンの押下 / ドラッグ / 解放。
/// 中ボタンはクリックでクリップボードを貼り付け、横ホイールは左右移動に使う。
/// 単独の移動イベントは捨てる。
pub fn map_mouse(kind: MouseEventKind, column: u16, row: u16) -> Option<Ckey> {
    use crate::mouse::{encode, MouseKind};
    match kind {
        MouseEventKind::ScrollUp => Some(encode(MouseKind::WheelUp, 0, 0)),
        MouseEventKind::ScrollDown => Some(encode(MouseKind::WheelDown, 0, 0)),
        MouseEventKind::ScrollLeft => Some(encode(MouseKind::WheelLeft, 0, 0)),
        MouseEventKind::ScrollRight => Some(encode(MouseKind::WheelRight, 0, 0)),
        MouseEventKind::Down(MouseButton::Middle) => {
            Some(encode(MouseKind::MiddlePress, row, column))
        }
        MouseEventKind::Up(MouseButton::Middle) => {
            Some(encode(MouseKind::MiddleRelease, row, column))
        }
        MouseEventKind::Down(MouseButton::Left) => Some(encode(MouseKind::Press, row, column)),
        MouseEventKind::Drag(MouseButton::Left) => Some(encode(MouseKind::Drag, row, column)),
        MouseEventKind::Up(MouseButton::Left) => Some(encode(MouseKind::Release, row, column)),
        MouseEventKind::Down(MouseButton::Right) => {
            Some(encode(MouseKind::RightPress, row, column))
        }
        MouseEventKind::Drag(MouseButton::Right) => Some(encode(MouseKind::RightDrag, row, column)),
        MouseEventKind::Up(MouseButton::Right) => {
            Some(encode(MouseKind::RightRelease, row, column))
        }
        _ => None,
    }
}

/// 候補文字列の最長共通事前部分列 (M-X 補完用)。
fn longest_common_prefix<'a>(items: &[&'a String]) -> &'a str {
    let Some(first) = items.first() else {
        return "";
    };
    let mut end = first.len();
    for item in items.iter().skip(1) {
        let bytes = item.as_bytes();
        let mut i = 0;
        while i < end && i < bytes.len() && first.as_bytes()[i] == bytes[i] {
            i += 1;
        }
        end = i;
        if end == 0 {
            break;
        }
    }
    &first[..end]
}

impl EditorIo for TerminalIo {
    fn prompt(&mut self, prompt: &str, default: Option<&str>) -> Option<String> {
        self.prompt_inner(prompt, default, false)
    }

    fn prompt_accept_esc(&mut self, prompt: &str, default: Option<&str>) -> Option<String> {
        self.prompt_inner(prompt, default, true)
    }

    /// M-X 用の補完プロンプト。TAB / SPACE で候補を補完し、
    /// 候補が複数残る場合は共通部分だけを埋めて一覧を表示する。
    fn prompt_completion(&mut self, prompt: &str, candidates: &[String]) -> Option<String> {
        let mut buf: Vec<u8> = Vec::new();
        let mut out = io::stdout();
        let _ = crossterm::execute!(out, Show);
        let last_row = terminal::size().map_or(24, |(_, r)| r).saturating_sub(1);
        loop {
            let shown =
                display::sanitize_terminal(&format!("{}{}", prompt, String::from_utf8_lossy(&buf)));
            let _ = crossterm::queue!(
                out,
                MoveTo(0, last_row as u16),
                Print(shown),
                Clear(ClearType::UntilNewLine)
            );
            let _ = out.flush();
            let k = self.next_key();
            if crate::keycode::is_mouse(k) {
                continue;
            }
            if k == PASTE_KEY {
                if let Some(text) = self.pop_paste() {
                    buf.extend_from_slice(&text);
                }
                continue;
            }
            if k == ctl(b'G') {
                return None;
            }
            if k == ctl(b'M') || k == b'\r' as Ckey || k == b'\n' as Ckey {
                break;
            }
            if k == ctl(b'H') || k == 8 || k == 127 {
                pop_utf8_char(&mut buf);
                continue;
            }
            if k == ctl(b'I') || k == b' ' as Ckey {
                let typed = String::from_utf8_lossy(&buf).into_owned();
                let matches: Vec<&String> = candidates
                    .iter()
                    .filter(|c| c.starts_with(&typed))
                    .collect();
                if !matches.is_empty() {
                    let common = longest_common_prefix(&matches).to_string();
                    let progressed = common.len() > typed.len();
                    if progressed {
                        buf = common.as_bytes().to_vec();
                    }
                    if matches.len() == 1 {
                        buf = matches[0].as_bytes().to_vec();
                    } else if !progressed || common.len() == typed.len() {
                        // それ以上詰められないなら候補を一行に並べて見せる。
                        let list = matches
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(" ");
                        let width = terminal::size()
                            .map_or(80, |(c, _)| c as usize)
                            .saturating_sub(1);
                        let short: String = list.chars().take(width).collect();
                        let _ = crossterm::queue!(
                            out,
                            MoveTo(0, last_row.saturating_sub(1) as u16),
                            Print(display::sanitize_terminal(&short)),
                            Clear(ClearType::UntilNewLine)
                        );
                    }
                }
                continue;
            }
            let c = code(k);
            if c >= 0x20 {
                buf.push(c);
            }
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    fn prompt_secret(&mut self, prompt: &str) -> Option<String> {
        // パスフレーズは UTF-8 バイト列として保持し、画面には一切表示しない。
        // プロンプト文字列自体も端末制御文字を含み得るので無害化する。
        let mut buf: Vec<u8> = Vec::new();
        let safe_prompt = display::sanitize_terminal(prompt);
        let mut out = io::stdout();
        let _ = crossterm::execute!(out, Show);
        loop {
            let _ = crossterm::queue!(
                out,
                MoveTo(
                    0,
                    terminal::size().map_or(24, |(_, r)| r).saturating_sub(1) as u16
                ),
                Print(&safe_prompt),
                Clear(ClearType::UntilNewLine)
            );
            let _ = out.flush();
            let k = self.next_key();
            // マウス (ホイール/ボタン) をプロンプトへの文字入力に使わない。
            if crate::keycode::is_mouse(k) {
                continue;
            }
            // ブラケットペーストはそのまま文字列として追加する。
            if k == PASTE_KEY {
                if let Some(text) = self.pop_paste() {
                    buf.extend_from_slice(&text);
                }
                continue;
            }
            if k == ctl(b'G') {
                return None;
            }
            if k == ctl(b'M') || k == b'\r' as Ckey || k == b'\n' as Ckey {
                break;
            }
            if k == ctl(b'H') || k == 8 || k == 127 {
                pop_utf8_char(&mut buf);
                continue;
            }
            let c = code(k);
            if c >= 0x20 {
                buf.push(c);
            }
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    fn yesno(&mut self, prompt: &str) -> bool {
        let mut out = io::stdout();
        let _ = crossterm::execute!(out, Show);
        let shown = display::sanitize_terminal(&format!("{} (y or n)? ", prompt));
        loop {
            let _ = crossterm::queue!(
                out,
                MoveTo(
                    0,
                    terminal::size().map_or(24, |(_, r)| r).saturating_sub(1) as u16
                ),
                Print(&shown),
                Clear(ClearType::UntilNewLine)
            );
            let _ = out.flush();
            let k = self.next_key();
            // マウスで yes/no を確定しない (再帰すると連続イベントでスタック枯渇する)。
            if crate::keycode::is_mouse(k) {
                continue;
            }
            return matches!(code(k), b'y' | b'Y');
        }
    }

    fn read_key(&mut self) -> Ckey {
        self.next_key()
    }

    fn read_key_timeout(&mut self, timeout: std::time::Duration) -> Option<Ckey> {
        if let Some(queued) = self
            .keys
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
        {
            return Some(queued);
        }
        if RESIZE_PENDING.load(Ordering::Relaxed) {
            return Some(RESIZE_KEY);
        }
        match event::poll(timeout) {
            Ok(true) => Some(self.next_key()),
            Ok(false) => None,
            Err(_) => Some(ctl(b'G')),
        }
    }

    fn suspend_terminal(&mut self) {
        let _ = terminal::disable_raw_mode();
        // 子プロセスへマウスレポート / ブラケットペーストの制御列が
        // そのまま届かないように、エディタ側の拡張モードを一時的に解除する。
        let _ = crossterm::execute!(
            io::stdout(),
            DisableBracketedPaste,
            DisableMouseCapture,
            crossterm::cursor::Show
        );
    }

    fn resume_terminal(&mut self) {
        let _ = terminal::enable_raw_mode();
        let _ = crossterm::execute!(
            io::stdout(),
            EnableMouseCapture,
            EnableBracketedPaste,
            crossterm::cursor::Hide
        );
    }

    fn take_paste(&mut self) -> Option<Vec<u8>> {
        self.pop_paste()
    }
}

/// 画面を描画してカーソルを目的位置へ移動する。
/// 前フレームとの差分だけを端末へ送出する (C 版 update() 相当)。
pub fn draw_diff(prev: Option<&Frame>, frame: &Frame) -> io::Result<()> {
    let mut out = io::stdout();
    let full = display::needs_full_redraw(prev, frame);
    let fg = color_of(frame.fg);
    let bg = color_of(frame.bg);
    if full {
        crossterm::queue!(out, Hide)?;
        if frame.color_on {
            crossterm::queue!(out, SetForegroundColor(fg), SetBackgroundColor(bg))?;
        }
    }
    for r in display::changed_rows(prev, frame) {
        crossterm::queue!(out, MoveTo(0, r as u16))?;
        print_row(
            &mut out,
            &frame.rows[r],
            frame.sel.get(r).map_or(&[][..], |v| v.as_slice()),
            frame.color_on,
            fg,
            bg,
        )?;
        crossterm::queue!(out, Clear(ClearType::UntilNewLine))?;
    }
    let rows = frame.rows.len();
    let modeline_changed = full || prev.is_none_or(|p| p.modeline != frame.modeline);
    if modeline_changed {
        // C 版と同じくモードラインは常に反転表示 (SGR 7)。
        // C 版の w_toprow + w_ntrows に相当する行はフレーム末尾の next 行。
        // フレーム最終行 (rows - 1) は通常のテキスト行なので、そこへ
        // モードラインを書くとスクロール時にテキストへ上書きされて消える。
        crossterm::queue!(out, SetAttribute(Attribute::Reverse))?;
        crossterm::queue!(
            out,
            MoveTo(0, rows as u16),
            Print(frame.modeline.clone()),
            Clear(ClearType::UntilNewLine)
        )?;
        // 反転を解除してからメッセージ行/カーソルを通常属性で描く。
        crossterm::queue!(out, SetAttribute(Attribute::Reset))?;
        if frame.color_on {
            crossterm::queue!(out, SetForegroundColor(fg), SetBackgroundColor(bg))?;
        }
    }
    // メッセージ行は毎回描く。プロンプト (C-X A 等) は Editor::message を
    // 通さず端末へ直接書くため、内容変更だけを見ると消えずに残る。
    crossterm::queue!(
        out,
        MoveTo(0, (rows + 1) as u16),
        Print(frame.message.clone()),
        Clear(ClearType::UntilNewLine)
    )?;
    if frame.color_on && !modeline_changed {
        crossterm::queue!(out, ResetColor)?;
    }
    if full
        || prev.is_none_or(|p| p.cursor_row != frame.cursor_row || p.cursor_col != frame.cursor_col)
    {
        crossterm::queue!(
            out,
            MoveTo(frame.cursor_col as u16, frame.cursor_row as u16)
        )?;
    }
    crossterm::queue!(out, Show)?;
    out.flush()
}

/// 互換ラッパー (全行描画)。
pub fn draw(frame: &Frame) -> io::Result<()> {
    draw_diff(None, frame)
}

/// 1 行を描く。選択中の文字は反転表示する。
///
/// 差分描画で行のテキストが変わっていなくても選択が変わった行は描き直される
/// (`display::changed_rows`)。カラー表示中は反転解除後に色を戻す必要がある。
fn print_row<W: Write>(
    out: &mut W,
    row: &str,
    sel: &[bool],
    color_on: bool,
    fg: Color,
    bg: Color,
) -> io::Result<()> {
    // 前の行の属性が残っていると、選択ハイライト (Reverse) がここの文字に
    // 引き継がれてしまう。行ごとに必ず標準属性から始める。
    if color_on {
        crossterm::queue!(out, SetForegroundColor(fg), SetBackgroundColor(bg))?;
    } else {
        crossterm::queue!(out, SetAttribute(Attribute::Reset))?;
    }
    let mut on = false;
    for (i, ch) in row.chars().enumerate() {
        let want = sel.get(i).copied().unwrap_or(false);
        if want != on {
            if want {
                crossterm::queue!(out, SetAttribute(Attribute::Reverse))?;
            } else {
                crossterm::queue!(out, SetAttribute(Attribute::Reset))?;
                if color_on {
                    crossterm::queue!(out, SetForegroundColor(fg), SetBackgroundColor(bg))?;
                }
            }
            on = want;
        }
        crossterm::queue!(out, Print(ch))?;
    }
    if on {
        crossterm::queue!(out, SetAttribute(Attribute::Reset))?;
        if color_on {
            crossterm::queue!(out, SetForegroundColor(fg), SetBackgroundColor(bg))?;
        }
    }
    Ok(())
}

pub fn enable() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    // 途中で失敗しても raw mode に取り残さないように、以降は失敗時にロールバックする。
    if let Err(e) = crossterm::execute!(io::stdout(), EnableMouseCapture) {
        let _ = terminal::disable_raw_mode();
        return Err(e);
    }
    if let Err(e) = crossterm::execute!(io::stdout(), EnableBracketedPaste) {
        let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
        let _ = terminal::disable_raw_mode();
        return Err(e);
    }
    Ok(())
}

pub fn disable() -> io::Result<()> {
    let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste);
    let _ = crossterm::execute!(io::stdout(), DisableMouseCapture);
    terminal::disable_raw_mode()
}

pub fn terminal_size() -> (usize, usize) {
    terminal::size()
        .map(|(c, r)| (r as usize, c as usize))
        .unwrap_or((24, 80))
}

/// 端末サイズ変更をエディタ状態へ反映する (C 版 `sigwinch` 相当)。
pub fn apply_resize(ed: &mut Editor, rows: usize, cols: usize) {
    ed.screen_rows = rows.max(3);
    ed.screen_cols = cols.max(1);
    let n = ed.windows.len().max(1);
    let body = ed.screen_rows.saturating_sub(2).max(1);
    let each = body / n;
    for (i, w) in ed.windows.iter_mut().enumerate() {
        w.rows = if i + 1 == n {
            body.saturating_sub(each * (n - 1)).max(1)
        } else {
            each.max(1)
        };
        w.flag = 0xff;
    }
    ed.window_pos.resize(ed.windows.len(), Default::default());
}

/// 編集ループ: 入力を読み、プレフィックスを処理し、描画する。
pub fn run(ed: &mut Editor) -> io::Result<()> {
    // C 版 recedit() と同じく、編集ループに入った時点で再帰レベルを 1 上げる。
    ed.reclevel += 1;
    let result = run_inner(ed);
    ed.reclevel -= 1;
    result
}

fn run_inner(ed: &mut Editor) -> io::Result<()> {
    let mut prev: Option<Frame> = None;
    while !ed.quit {
        if RESIZE_PENDING.swap(false, Ordering::Relaxed) {
            let (rows, cols) = terminal_size();
            apply_resize(ed, rows, cols);
            prev = None; // リサイズ時は全行を描き直す
        }
        ed.preview_poll();
        let f = display::frame(ed);
        draw_diff(prev.as_ref(), &f)?;
        prev = Some(f);
        // プレビュー実行中はキー待ちの間も 50ms ごとに出力を回収・描画する。
        // これがないと grip の "Running on ..." がキーを押すまで出ない。
        let k = if ed.preview.is_some() {
            loop {
                if let Some(k) = ed.io.read_key_timeout(std::time::Duration::from_millis(50)) {
                    break k;
                }
                ed.preview_poll();
                let f = display::frame(ed);
                draw_diff(prev.as_ref(), &f)?;
                prev = Some(f);
            }
        } else {
            ed.read_key()
        };
        if k == RESIZE_KEY {
            continue;
        }
        // 端末からのブラケットペースト: ドット位置へそのまま挿入する。
        if k == PASTE_KEY {
            if let Some(text) = ed.take_paste() {
                let n = text.len();
                if ed.insert_snippet(&text) {
                    ed.mlwrite(format!("[Pasted {} bytes]", n));
                }
            }
            continue;
        }
        // 前のコマンドが出したメッセージを、次のキーが来た時点で消す
        // (C 版 recedit() の mlerase() 相当)。消さないと draw_diff が
        // 内容不変と判断し、メッセージ行が画面に残り続ける。
        if ed.mpresf {
            ed.clear_message();
            let cur = display::frame(ed);
            draw_diff(prev.as_ref(), &cur)?;
            prev = Some(cur);
        }
        // マウスはプレフィックス処理やマクロ記録を挟まず直接適用する。
        if let Some(ev) = crate::mouse::decode(k) {
            ed.mouse_event(ev);
            continue;
        }
        if let Some((k2, f, n)) = ed.feed_key(k) {
            ed.record_key(k2, f, n);
            let _ = ed.execute(k2, f, n);
        }
    }
    Ok(())
}

/// テスト用のスクリプト I/O。プロンプトへの回答とキーを事前に設定する。
#[derive(Default)]
pub struct ScriptedIo {
    pub prompts: std::collections::VecDeque<String>,
    pub answers: std::collections::VecDeque<bool>,
    pub keys: std::collections::VecDeque<Ckey>,
}

impl ScriptedIo {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_prompts(v: &[&str]) -> Self {
        ScriptedIo {
            prompts: v.iter().map(|s| s.to_string()).collect(),
            answers: std::collections::VecDeque::new(),
            keys: std::collections::VecDeque::new(),
        }
    }
}

impl EditorIo for ScriptedIo {
    fn prompt(&mut self, _prompt: &str, _default: Option<&str>) -> Option<String> {
        self.prompts.pop_front()
    }
    fn yesno(&mut self, _prompt: &str) -> bool {
        self.answers.pop_front().unwrap_or(false)
    }
    fn read_key(&mut self) -> Ckey {
        self.keys.pop_front().unwrap_or(ctl(b'G'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::{WHEELDOWN, WHEELUP};

    #[test]
    fn map_ctrl_and_meta() {
        assert_eq!(
            map_key(KeyCode::Char('a'), KeyModifiers::CONTROL),
            ctl(b'A')
        );
        assert_eq!(map_key(KeyCode::Char('f'), KeyModifiers::ALT), meta(b'f'));
        assert_eq!(map_key(KeyCode::Enter, KeyModifiers::NONE), ctl(b'M'));
        assert_eq!(map_key(KeyCode::Backspace, KeyModifiers::NONE), ctl(b'H'));
        assert_eq!(
            map_key(KeyCode::Up, KeyModifiers::NONE),
            spec(meta(b'A') as u8)
        );
    }

    #[test]
    fn completion_common_prefix() {
        let names: Vec<String> = ["filefind", "filesave", "fileread"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let refs: Vec<&String> = names.iter().collect();
        assert_eq!(longest_common_prefix(&refs), "file");
        let names: Vec<String> = vec!["one".into(), "two".into()];
        let refs: Vec<&String> = names.iter().collect();
        assert_eq!(longest_common_prefix(&refs), "");
    }

    #[test]
    fn mouse_events_map_to_pseudo_keys() {
        assert_eq!(map_mouse(MouseEventKind::ScrollUp, 3, 4), Some(WHEELUP));
        assert_eq!(map_mouse(MouseEventKind::ScrollDown, 3, 4), Some(WHEELDOWN));
        let press = map_mouse(MouseEventKind::Down(MouseButton::Left), 7, 2).unwrap();
        let ev = crate::mouse::decode(press).unwrap();
        assert_eq!(ev.kind, crate::mouse::MouseKind::Press);
        assert_eq!((ev.row, ev.col), (2, 7));
        // 中ボタンと横スクロールも疑似キーへ変換する。単独移動だけ捨てる。
        for (kind, expected, coords) in [
            (
                MouseEventKind::Down(MouseButton::Middle),
                crate::mouse::MouseKind::MiddlePress,
                (5, 4),
            ),
            (
                MouseEventKind::Up(MouseButton::Middle),
                crate::mouse::MouseKind::MiddleRelease,
                (5, 4),
            ),
            (
                MouseEventKind::ScrollLeft,
                crate::mouse::MouseKind::WheelLeft,
                (0, 0),
            ),
            (
                MouseEventKind::ScrollRight,
                crate::mouse::MouseKind::WheelRight,
                (0, 0),
            ),
        ] {
            let ev = crate::mouse::decode(map_mouse(kind, 4, 5).unwrap()).unwrap();
            assert_eq!(ev.kind, expected);
            assert_eq!((ev.row, ev.col), coords);
        }
        assert_eq!(map_mouse(MouseEventKind::Moved, 1, 1), None);
        // 右ボタンはコピー/ペースト用に使う。
        for kind in [
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::Drag(MouseButton::Right),
            MouseEventKind::Up(MouseButton::Right),
        ] {
            let ev = crate::mouse::decode(map_mouse(kind, 4, 5).unwrap()).unwrap();
            assert_eq!((ev.row, ev.col), (5, 4));
        }
    }
}

fn color_of(spec: crate::editor::ColorSpec) -> Color {
    match spec {
        crate::editor::ColorSpec::Default => Color::Reset,
        crate::editor::ColorSpec::Ansi(n) => Color::AnsiValue(n),
        crate::editor::ColorSpec::Rgb(r, g, b) => Color::Rgb { r, g, b },
    }
}

#[cfg(test)]
mod color_tests {
    use super::*;

    #[test]
    fn apply_resize_updates_window_rows() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        apply_resize(&mut ed, 40, 100);
        assert_eq!(ed.screen_rows, 40);
        assert_eq!(ed.screen_cols, 100);
        assert_eq!(ed.window().rows, 38);
    }
}
