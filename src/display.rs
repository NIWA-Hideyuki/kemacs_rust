//! 画面表示。C 版 `display.C_` の vtputc/update に相当する簡易フレーム生成。
//! 実際の端末制御は `input.rs` が ANSI / crossterm で行う。

use crate::buffer::{BFCHG, MDBINARY, MDMDMOD, MDVIEW};
use crate::editor::{ColorSpec, Editor};

use std::ffi::c_char;
use std::os::raw::{c_int, c_long};

/// 端末へそのまま書き出す文字列に含めてはならない文字。
/// C0/C1 制御文字・DEL に加え、双方向テキスト制御 (視覚的ななりすまし) も含む。
fn is_unsafe_control(ch: char) -> bool {
    let c = ch as u32;
    ch.is_control()
        || (0x202a..=0x202e).contains(&c)
        || (0x2066..=0x2069).contains(&c)
        || c == 0x200e
        || c == 0x200f
}

/// 制御文字を可視的な `^X` 表記へ変換する。
fn control_escape(ch: char) -> String {
    let c = ch as u32;
    if c < 0x20 {
        format!("^{}", (c as u8 + b'@') as char)
    } else if c == 0x7f {
        "^?".to_string()
    } else {
        format!("^{:02X}", c)
    }
}

/// ファイル名・メッセージ・プロンプトなど、端末へ直接 Print する文字列を無害化する。
/// 生の ESC が残ると OSC 52 によるクリップボード書換や CSI による端末操作が可能になる。
pub fn sanitize_terminal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if is_unsafe_control(ch) {
            out.push_str(&control_escape(ch));
        } else {
            out.push(ch);
        }
    }
    out
}

#[repr(C)]
struct Tm {
    tm_sec: c_int,
    tm_min: c_int,
    tm_hour: c_int,
    tm_mday: c_int,
    tm_mon: c_int,
    tm_year: c_int,
    tm_wday: c_int,
    tm_yday: c_int,
    tm_isdst: c_int,
    tm_gmtoff: c_long,
    tm_zone: *const c_char,
}

extern "C" {
    fn time(tloc: *mut i64) -> i64;
    fn localtime_r(timer: *const i64, result: *mut Tm) -> *mut Tm;
}

/// C 版 `getclock()` と同じくローカル時刻の `HH:MM`。
/// libc の localtime_r() を使い、TZ / /etc/localtime を尊重する。
fn local_hhmm() -> String {
    let secs = unsafe { time(std::ptr::null_mut()) };
    let mut tm: Tm = unsafe { std::mem::zeroed() };
    if !unsafe { localtime_r(&secs, &mut tm) }.is_null() {
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    } else {
        // 失敗時は従来どおり UTC へフォールバックする。
        let s = secs.rem_euclid(86_400);
        format!("{:02}:{:02}", s / 3600, (s / 60) % 60)
    }
}

/// バイト列の先頭から `tabsize` を考慮した表示桁数を返す。
pub fn column_of(bytes: &[u8], tabsize: usize) -> usize {
    let mut col = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\t' {
            let ts = tabsize.max(1);
            col += ts - col % ts;
            i += 1;
            continue;
        }
        let clen = char_len(&bytes[i..]);
        let s = String::from_utf8_lossy(&bytes[i..i + clen]);
        let w = if clen == 1 && bytes[i] < 0x20 {
            2
        } else {
            s.chars()
                .next()
                .and_then(unicode_width::UnicodeWidthChar::width)
                .unwrap_or(1)
        };
        col += w;
        i += clen;
    }
    col
}

fn char_len(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    for n in 1..=bytes.len().min(4) {
        if std::str::from_utf8(&bytes[..n]).is_ok() {
            return n;
        }
    }
    1
}

/// conceal 対象のマーカー位置を false にした表を作る。
fn conceal_flags(bytes: &[u8]) -> Vec<bool> {
    let mut keep = vec![true; bytes.len()];
    let mut i = 0usize;
    let markers: [&[u8]; 7] = [b"**", b"__", b"~~", b"`", b"*", b"_", b"~"];
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            keep[i] = false;
            i += 2;
            continue;
        }
        // [text](url) : 括弧と URL を隠し、テキストは残す
        if bytes[i] == b'[' {
            if let Some(close) = bytes[i + 1..].iter().position(|&c| c == b']') {
                let close = i + 1 + close;
                if close + 1 < bytes.len() && bytes[close + 1] == b'(' {
                    if let Some(end) = bytes[close + 2..].iter().position(|&c| c == b')') {
                        let end = close + 2 + end;
                        keep[i] = false;
                        keep[close] = false;
                        keep[close + 1] = false;
                        keep[end] = false;
                        keep[close + 2..end].fill(false);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        let mut matched = false;
        for m in markers {
            if i + m.len() >= bytes.len() || &bytes[i..i + m.len()] != m {
                continue;
            }
            if let Some(rel) = bytes[i + m.len()..].windows(m.len()).position(|w| w == m) {
                let end = i + m.len() + rel;
                if end > i + m.len() {
                    keep[i..i + m.len()].fill(false);
                    keep[end..end + m.len()].fill(false);
                    i = end + m.len();
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            i += 1;
        }
    }
    keep
}

/// Markdown の強調記号を隠して行を描画する (C 版 conceal 相当)。
/// 返す対応表は元バイト位置 → 表示桁。
pub fn render_line_concealed(bytes: &[u8], tabsize: usize, conceal: bool) -> (String, Vec<usize>) {
    if !conceal {
        return render_line(bytes, tabsize);
    }
    let keep = conceal_flags(bytes);
    let mut filtered = Vec::with_capacity(bytes.len());
    let mut orig_of = Vec::with_capacity(bytes.len());
    for (i, &b) in bytes.iter().enumerate() {
        if keep[i] {
            filtered.push(b);
            orig_of.push(i);
        }
    }
    let (text, fmap) = render_line(&filtered, tabsize);
    let mut map = Vec::with_capacity(bytes.len() + 1);
    let mut j = 0usize;
    for o in 0..=bytes.len() {
        while j < orig_of.len() && orig_of[j] < o {
            j += 1;
        }
        map.push(fmap[j]);
    }
    (text, map)
}

/// 1 行を画面用文字列に変換し、バイトオフセット -> 表示桁の対応表を返す。
///
/// 対応表は「バイト位置ごと」に 1 エントリを持つ (長さ = bytes.len() + 1)。
/// マルチバイト文字の途中のバイトには、その文字の先頭桁を記録する。
/// インデックスをバイトオフセットとして使う側 (カーソル位置・選択ハイライト・
/// マウスの位置換算) はこれに依存している。
pub fn render_line(bytes: &[u8], tabsize: usize) -> (String, Vec<usize>) {
    let mut out = String::new();
    let mut map = Vec::with_capacity(bytes.len() + 1);
    let mut col = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\t' {
            let ts = tabsize.max(1);
            let pad = ts - col % ts;
            map.push(col);
            out.push_str(&" ".repeat(pad));
            col += pad;
            i += 1;
        } else {
            let clen = char_len(&bytes[i..]);
            // 文字の全バイト位置に同じ開始桁を入れる (途中位置への問い合わせ対策)。
            for _ in 0..clen {
                map.push(col);
            }
            if clen == 1 && bytes[i] < 0x20 {
                out.push('^');
                out.push((bytes[i] + b'@') as char);
                col += 2;
            } else {
                let s = String::from_utf8_lossy(&bytes[i..i + clen]).to_string();
                if let Some(ch) = s.chars().next() {
                    if is_unsafe_control(ch) {
                        let e = control_escape(ch);
                        col += e.chars().count();
                        out.push_str(&e);
                        i += clen;
                        continue;
                    }
                }
                let w = s
                    .chars()
                    .next()
                    .and_then(unicode_width::UnicodeWidthChar::width)
                    .unwrap_or(1);
                out.push_str(&s);
                col += w;
            }
            i += clen;
        }
    }
    map.push(col);
    (out, map)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub rows: Vec<String>,
    /// 各行の文字ごとの選択ハイライト (マウス/リージョン選択)。rows と同じ長さ。
    pub sel: Vec<Vec<bool>>,
    pub modeline: String,
    pub message: String,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub fg: ColorSpec,
    pub bg: ColorSpec,
    pub color_on: bool,
}

/// ドットが画面内に入るように window.top を調整する (C 版 `scroll()` 相当)。
pub fn adjust_top(ed: &mut Editor) {
    let rows = ed.window().rows.max(1);
    let dotline = ed.buffer().dot.line;
    let top = ed.window().top;
    let newtop = if dotline < top {
        dotline
    } else if dotline >= top + rows {
        dotline.saturating_sub(rows - 1)
    } else {
        top
    };
    if newtop != top {
        ed.window_mut().top = newtop;
    }
    ed.window_mut().flag = 0;
}

/// C 版 `prgname()` / `version()` 相当。
pub const PRGNAME: &str = "日本語μEMACS";
pub const VERSION: &str = "2.1k";

fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(1))
        .sum()
}

fn truncate_width(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut col = 0usize;
    for c in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1);
        if col + w > max {
            break;
        }
        out.push(c);
        col += w;
    }
    out
}

/// C 版 `code_string()` 相当 (LF のときは改行種別を省略)。
fn code_string(b: &crate::buffer::Buffer) -> String {
    // C 版と同じく BINARY モードではコード名を表示しない。
    if b.mode & MDBINARY != 0 {
        return String::new();
    }
    let prefix = match b.eol {
        crate::encoding::Eol::Lf => "",
        crate::encoding::Eol::Cr => "CR/",
        crate::encoding::Eol::Crlf => "CRLF/",
    };
    format!("{}{}", prefix, b.code.as_str())
}

enum MLinePart {
    Text(String),
    Dash,
    Fill,
}

fn expand_modeline(ed: &Editor) -> String {
    let b = ed.buffer();
    let mode_codes: String = (0..crate::buffer::MODE_NAMES.len())
        .filter(|i| b.mode & (1u32 << i) != 0)
        .map(|i| crate::buffer::MODE_CODES[i] as char)
        .collect();
    let mode_names: String = (0..crate::buffer::MODE_NAMES.len())
        .filter(|i| b.mode & (1u32 << i) != 0)
        .map(|i| crate::buffer::MODE_NAMES[i])
        .collect::<Vec<_>>()
        .join(" ");
    let fname = b.fname.clone().unwrap_or_default();
    let chars: Vec<char> = ed.mode_line_format.chars().collect();
    let mut parts: Vec<MLinePart> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] != '%' || i + 1 >= chars.len() {
            parts.push(MLinePart::Text(chars[i].to_string()));
            i += 1;
            continue;
        }
        let c = chars[i + 1];
        let text = match c {
            '*' => {
                if b.mode & MDVIEW != 0 {
                    "%".to_string()
                } else if b.flags & BFCHG != 0 {
                    "*".to_string()
                } else {
                    "=".to_string()
                }
            }
            'p' | 'P' => PRGNAME.to_string(),
            'v' | 'V' => VERSION.to_string(),
            'm' => mode_codes.clone(),
            'M' => mode_names.clone(),
            'b' | 'B' => b.name.clone(),
            'f' | 'F' => {
                if c == 'f' {
                    fname.rsplit('/').next().unwrap_or(&fname).to_string()
                } else {
                    fname.clone()
                }
            }
            'c' | 'C' => code_string(b),
            'l' => (b.dot.line + 1).to_string(),
            't' | 'T' => local_hhmm(),
            '<' | '>' => {
                // C 版 reclevel と同じく、再帰の外側では 0 文字、
                // 1 段下がるごとに 1 文字増える (最大 64)。
                let n = (ed.reclevel.saturating_sub(1) as usize).min(64);
                c.to_string().repeat(n)
            }
            '%' => "%".to_string(),
            '=' => {
                parts.push(MLinePart::Dash);
                i += 2;
                continue;
            }
            '-' => {
                parts.push(MLinePart::Fill);
                i += 2;
                continue;
            }
            _ => format!("%{}", c),
        };
        parts.push(MLinePart::Text(sanitize_terminal(&text)));
        i += 2;
    }
    let fixed: usize = parts
        .iter()
        .map(|p| match p {
            MLinePart::Text(s) => display_width(s),
            MLinePart::Dash => 1,
            MLinePart::Fill => 0,
        })
        .sum();
    let fill = ed.screen_cols.saturating_sub(fixed).min(4096);
    let mut out = String::new();
    for p in parts {
        match p {
            MLinePart::Text(s) => out.push_str(&s),
            MLinePart::Dash => out.push('='),
            MLinePart::Fill => out.push_str(&"=".repeat(fill)),
        }
    }
    truncate_width(&out, ed.screen_cols.min(4096))
}

pub fn frame(ed: &mut Editor) -> Frame {
    adjust_top(ed);
    let cols = ed.screen_cols;
    let rows_win = ed.window().rows;
    let top = ed.window().top;
    let gutter = if ed.show_line_numbers {
        ed.line_number_width.min(8)
    } else {
        0
    };
    // mark..dot のバイト範囲 (画面上のどの行をハイライトするか使う)。
    let region: Option<(usize, usize)> = {
        let b = ed.buffer();
        match b.mark {
            None => None,
            Some(m) => {
                let (lo, hi) = if m <= b.dot { (m, b.dot) } else { (b.dot, m) };
                let a = b.pos_to_offset(lo);
                let z = b.pos_to_offset(hi);
                if z > a {
                    Some((a, z))
                } else {
                    None
                }
            }
        }
    };
    let b = ed.buffer();
    let mut rows = Vec::with_capacity(rows_win);
    let mut sels = Vec::with_capacity(rows_win);
    for r in 0..rows_win {
        let li = top + r;
        let line_start = b.pos_to_offset(crate::buffer::Pos::new(li, 0));
        let line_len = b.line_len(li);
        let mut line = String::new();
        if gutter > 0 && li < b.lines.len() && li + 1 < b.lines.len() + 1 {
            line.push_str(&format!(
                "{:>w$}",
                li + 1,
                w = gutter.saturating_sub(1).max(1)
            ));
            line.push(' ');
        } else if gutter > 0 {
            line.push_str(&" ".repeat(gutter));
        }
        let conceal = ed.md_conceal && b.mode & MDMDMOD != 0;
        let (text, map) = render_line_concealed(b.line_or_sentinel(li), ed.tabsize, conceal);
        line.push_str(&text);
        // 文字数ではなく表示桁数で切り詰める。全角文字が混じると
        // chars().take(cols) では桁 overflow し、端末が次行 (モードライン) へ
        // 折り返して上書きしてしまう。
        let truncated = truncate_width(&line, cols);
        let flags = selection_flags(&map, line_start, line_len, region, gutter, &truncated, cols);
        rows.push(truncated);
        sels.push(flags);
    }
    let dotline = b.dot.line;
    let conceal = ed.md_conceal && b.mode & MDMDMOD != 0;
    let (_, map) = render_line_concealed(b.line_or_sentinel(dotline), ed.tabsize, conceal);
    let cursor_row = dotline.saturating_sub(top).min(rows_win.saturating_sub(1));
    let cursor_col = (gutter + *map.get(b.dot.off).unwrap_or(map.last().unwrap_or(&0)))
        .min(cols.saturating_sub(1));
    let modeline = expand_modeline(ed);
    let message = truncate_width(&sanitize_terminal(&ed.message), cols);
    Frame {
        rows,
        sel: sels,
        modeline,
        message,
        cursor_row,
        cursor_col,
        fg: ed.fg,
        bg: ed.bg,
        color_on: ed.color_on,
    }
}

/// 1 行ぶんの選択ハイライト (表示されている文字ごとのフラグ) を作る。
///
/// `map` は `render_line_concealed` が返す「バイト位置 -> 行頭からの表示桁」。
/// `region` はバッファ全体のバイト範囲 [a, b)。`line_start` はその行頭の
/// バイトオフセット、`gutter` は行番号ガーターの幅。
fn selection_flags(
    map: &[usize],
    line_start: usize,
    line_len: usize,
    region: Option<(usize, usize)>,
    gutter: usize,
    row: &str,
    cols: usize,
) -> Vec<bool> {
    let limit = cols.min(gutter + map.last().copied().unwrap_or(0));
    let mut on_col = vec![false; limit];
    if let Some((a, b)) = region {
        let lo = a.saturating_sub(line_start);
        let hi = b.saturating_sub(line_start).min(line_len);
        for i in lo..hi {
            let start = gutter + map[i];
            let end = gutter + map.get(i + 1).copied().unwrap_or(start + 1);
            for c in start..end.max(start + 1) {
                if let Some(f) = on_col.get_mut(c) {
                    *f = true;
                }
            }
        }
    }
    let mut out = Vec::with_capacity(row.chars().count());
    let mut col = 0usize;
    for ch in row.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        out.push((col..col + w).any(|c| on_col.get(c).copied().unwrap_or(false)));
        col += w;
    }
    out
}

/// 前フレームと比べて書き換える必要のある行番号 (C 版 updpos/update 相当)。
pub fn changed_rows(prev: Option<&Frame>, cur: &Frame) -> Vec<usize> {
    match prev {
        None => (0..cur.rows.len()).collect(),
        Some(p) if p.rows.len() != cur.rows.len() || p.sel.len() != cur.sel.len() => {
            (0..cur.rows.len()).collect()
        }
        // 選択ハイライトだけが変わった行も描き直す必要がある
        // (ドラッグ中にテキストは変わらないため)。
        Some(p) => (0..cur.rows.len())
            .filter(|&i| p.rows.get(i) != cur.rows.get(i) || p.sel.get(i) != cur.sel.get(i))
            .collect(),
    }
}

/// 全体再描画が必要か (サイズ・色設定の変化)。
pub fn needs_full_redraw(prev: Option<&Frame>, cur: &Frame) -> bool {
    match prev {
        None => true,
        Some(p) => {
            p.rows.len() != cur.rows.len()
                || p.fg != cur.fg
                || p.bg != cur.bg
                || p.color_on != cur.color_on
        }
    }
}

#[cfg(test)]
mod modeline_extra_tests {
    use super::*;
    use crate::input::ScriptedIo;

    fn ed() -> Editor {
        Editor::new(Box::new(ScriptedIo::new()), 24, 80)
    }

    #[test]
    fn modeline_time_is_local_hhmm() {
        let t = local_hhmm();
        let (h, m) = t.split_once(':').expect("HH:MM");
        assert_eq!(h.len(), 2);
        assert_eq!(m.len(), 2);
        assert!(h.parse::<u32>().unwrap() < 24);
        assert!(m.parse::<u32>().unwrap() < 60);
        let mut e = ed();
        e.mode_line_format = "%t".to_string();
        assert_eq!(expand_modeline(&e), t);
    }

    #[test]
    fn modeline_angle_brackets_follow_reclevel() {
        let mut e = ed();
        e.mode_line_format = "%<-%>".to_string();
        // C 版同様、外側 (reclevel=1) では何も出さない。
        e.reclevel = 1;
        assert_eq!(expand_modeline(&e), "-");
        e.reclevel = 3;
        assert_eq!(expand_modeline(&e), "<<->>");
        e.reclevel = 100;
        e.screen_cols = 200;
        assert_eq!(
            expand_modeline(&e),
            format!("{}-{}", "<".repeat(64), ">".repeat(64))
        );
    }

    #[test]
    fn modeline_code_is_empty_in_binary_mode() {
        let mut e = ed();
        e.buffer_mut().mode |= MDBINARY;
        assert_eq!(code_string(e.buffer()), "");
    }
}

#[cfg(test)]
mod diff_tests {
    use super::*;

    fn frame(rows: &[&str]) -> Frame {
        Frame {
            rows: rows.iter().map(|s| s.to_string()).collect(),
            sel: vec![Vec::new(); rows.len()],
            modeline: "line 1".to_string(),
            message: String::new(),
            cursor_row: 0,
            cursor_col: 1,
            fg: ColorSpec::Default,
            bg: ColorSpec::Default,
            color_on: false,
        }
    }

    #[test]
    fn markdown_conceal_hides_emphasis() {
        let line = b"**bold** and `code` [txt](url)";
        let (plain, _) = render_line_concealed(line, 8, false);
        let (hidden, _) = render_line_concealed(line, 8, true);
        assert_eq!(plain, "**bold** and `code` [txt](url)");
        assert_eq!(hidden, "bold and code txt");
        let (_, map) = render_line_concealed(line, 8, true);
        assert_eq!(map[2], 0);
        assert_eq!(map[line.len()], 17);
    }

    #[test]
    fn only_modified_rows_change() {
        let a = frame(&["abc", "def", "ghi"]);
        let mut b = frame(&["abc", "dXf", "ghi"]);
        assert_eq!(changed_rows(Some(&a), &b), vec![1]);
        assert!(!needs_full_redraw(Some(&a), &b));
        b.cursor_col = 2;
        assert_eq!(changed_rows(Some(&a), &b), vec![1]);
        b.rows.push("new".to_string());
        assert!(needs_full_redraw(Some(&a), &b));
    }

    #[test]
    fn color_change_forces_full_redraw() {
        let a = frame(&["x"]);
        let mut b = a.clone();
        b.color_on = true;
        assert!(needs_full_redraw(Some(&a), &b));
    }
}

#[cfg(test)]
mod modeline_tests {
    use super::*;
    use crate::editor::Editor;
    use crate::encoding::Eol;
    use crate::input::ScriptedIo;

    #[test]
    fn huge_screen_width_does_not_allocate() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.screen_cols = usize::MAX;
        let f = frame(&mut ed);
        assert!(f.modeline.chars().count() <= 4096 + 128);
    }

    #[test]
    fn c_style_default_modeline() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.buffer_mut().eol = Eol::Crlf;
        let f = frame(&mut ed);
        let expected = format!(
            "== 日本語μEMACS 2.1k () == main == File:  == CRLF/UTF8 {}",
            "=".repeat(25)
        );
        assert_eq!(f.modeline, expected);
    }

    #[test]
    fn render_line_map_is_per_byte_for_wide_chars() {
        let (text, map) = crate::display::render_line("あい".as_bytes(), 8);
        assert_eq!(text, "あい");
        // マルチバイト文字の途中にもエントリがある (長さ = バイト数 + 1)。
        assert_eq!(map.len(), "あい".len() + 1);
        assert_eq!(map.as_slice(), &[0, 0, 0, 2, 2, 2, 4]);
    }

    #[test]
    fn cursor_column_is_correct_after_japanese_paste() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.buffer_mut().insert_bytes("あいうえお".as_bytes());
        ed.buffer_mut().goto_bob();
        // 「え」の手前 (バイトオフセット 9 = 表示列 6)
        ed.buffer_mut().dot = crate::buffer::Pos::new(0, 9);
        let f = frame(&mut ed);
        assert_eq!(f.cursor_col, 6);
        // 行末 (オフセット 15 = 表示列 10)
        ed.buffer_mut().dot = crate::buffer::Pos::new(0, 15);
        let f = frame(&mut ed);
        assert_eq!(f.cursor_col, 10);
    }

    #[test]
    fn selection_covers_wide_chars_correctly() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.buffer_mut().insert_bytes("あいうえお".as_bytes());
        ed.buffer_mut().goto_bob();
        // 「い」の先頭 (バイト 3) から「え」の先頭 (バイト 9) まで。
        ed.buffer_mut().mark = Some(crate::buffer::Pos::new(0, 3));
        ed.buffer_mut().dot = crate::buffer::Pos::new(0, 9);
        let f = frame(&mut ed);
        assert_eq!(f.sel[0], vec![false, true, true, false, false]);
    }

    #[test]
    fn frame_rows_never_exceed_screen_width_with_wide_chars() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 20);
        ed.show_line_numbers = true;
        ed.line_number_width = 6;
        ed.buffer_mut().insert_bytes(
            "日本語日本語日本語日本語日本語日本語日本語日本語日本語日本語".as_bytes(),
        );
        let f = frame(&mut ed);
        for row in &f.rows {
            assert!(
                display_width(row) <= ed.screen_cols,
                "row wider than screen: {:?} ({})",
                row,
                display_width(row)
            );
        }
        assert!(display_width(&f.message) <= ed.screen_cols);
    }

    #[test]
    fn frame_marks_mouse_selection() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.buffer_mut().insert_bytes(b"abcdef\nghijkl\nmnopqr\n");
        ed.buffer_mut().goto_bob();
        ed.buffer_mut().mark = Some(crate::buffer::Pos::new(0, 2));
        ed.buffer_mut().dot = crate::buffer::Pos::new(1, 3);
        let f = frame(&mut ed);
        assert_eq!(f.sel[0], vec![false, false, true, true, true, true]);
        // 2行目は 3 バイト目まで (領域は 0 行目の 2 文字目から 1 行目の 3 文字目)。
        assert_eq!(f.sel[1], vec![true, true, true, false, false, false]);
        assert_eq!(f.sel[2], vec![false; 6]);
    }

    #[test]
    fn selection_changes_only_redraws_affected_rows() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.buffer_mut().insert_bytes(b"abcdef\nghijkl\nmnopqr\n");
        ed.buffer_mut().goto_bob();
        ed.buffer_mut().mark = Some(crate::buffer::Pos::new(0, 2));
        let before = frame(&mut ed);
        // ドラッグはテキストを変えないが、選択範囲は変わる。
        ed.buffer_mut().dot = crate::buffer::Pos::new(1, 3);
        let after = frame(&mut ed);
        assert_eq!(before.rows, after.rows);
        assert_eq!(changed_rows(Some(&before), &after), vec![0, 1]);
    }

    #[test]
    fn gutter_is_not_highlighted() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.show_line_numbers = true;
        ed.line_number_width = 6;
        ed.buffer_mut().insert_bytes(b"abcdef\nghijkl\n");
        ed.buffer_mut().goto_bob();
        ed.buffer_mut().mark = Some(crate::buffer::Pos::new(0, 0));
        ed.buffer_mut().dot = crate::buffer::Pos::new(0, 2);
        let f = frame(&mut ed);
        // 行は "     1 abcdef" (ガーター 6 + 本文 6)。ガーターは選択外。
        assert_eq!(&f.rows[0][..12], "    1 abcdef");
        assert_eq!(f.sel[0][..6], [false; 6]);
        assert_eq!(&f.sel[0][6..9], [true, true, false]);
    }

    #[test]
    fn sanitize_terminal_escapes_control_sequences() {
        let evil = "x\x1b]52;c;YQ==\x07y\u{009b}31m\u{202e}z";
        let safe = sanitize_terminal(evil);
        assert!(!safe.contains('\x1b'));
        assert!(!safe.contains('\u{009b}'));
        assert!(!safe.contains('\u{202e}'));
        assert!(safe.contains("^[") && safe.contains("^9B") && safe.contains("^202E"));
    }

    #[test]
    fn modeline_and_message_cannot_inject_terminal_sequences() {
        let mut ed = Editor::new(Box::new(ScriptedIo::new()), 24, 80);
        ed.buffer_mut().fname = Some("a\x1b]52;c;YQ==\x07b".to_string());
        ed.mlwrite("bad\x1b[2Jmessage");
        let f = frame(&mut ed);
        assert!(!f.modeline.contains('\x1b'));
        assert!(!f.message.contains('\x1b'));
    }

    #[test]
    fn render_line_escapes_c1_and_del_with_byte_map() {
        let (text, map) = render_line(b"a\xc2\x9b\x7fb", 8);
        assert_eq!(map.len(), 6);
        assert!(!text.contains('\u{009b}'));
        assert!(text.contains("^9B") && text.contains("^?"));
    }
}
