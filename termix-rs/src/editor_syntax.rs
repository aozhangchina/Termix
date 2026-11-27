//! 内置编辑器的语法高亮。
//!
//! 和 `syntax.rs`（终端行的叠加着色）不同，这里直接给 egui 生成 `LayoutJob`：
//! 每种语言一套极简词法（注释 / 字符串 / 数字 / 关键字 / 函数名 / 操作符），
//! 按扩展名选规则。配色是**浅色主题**（编辑器是白底），不能用终端那套亮色。
//!
//! 关键取舍：
//! 1. 不换行（`wrap.max_width = INFINITY`），一行就是一个 galley row，
//!    长行靠横向滚动，避免几千行的长文件被折成上万行、把窗口撑爆；
//! 2. 大文件自动退回纯文本（见 `MAX_HIGHLIGHT_BYTES`），否则每帧给几 MB
//!    文字做着色 + 排版会把界面拖死；
//! 3. 文本没变时由调用方（`EditorWin`）缓存 galley，这里只管排版。

use std::sync::Arc;

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Galley, Ui};

/// 超过这个大小就不做高亮了（仍可编辑，只是纯色）
pub const MAX_HIGHLIGHT_BYTES: usize = 128 * 1024;

/// 浅色底上的语义色（参考 GitHub Light 的配色）
const TXT: Color32 = Color32::from_rgb(0x1c, 0x23, 0x33);
const KW: Color32 = Color32::from_rgb(0xcf, 0x22, 0x2e);
const FN: Color32 = Color32::from_rgb(0x82, 0x50, 0xdf);
const STR: Color32 = Color32::from_rgb(0x0a, 0x76, 0x3d);
const NUM: Color32 = Color32::from_rgb(0xb3, 0x59, 0x00);
const CMT: Color32 = Color32::from_rgb(0x6e, 0x77, 0x81);
const OP: Color32 = Color32::from_rgb(0x05, 0x50, 0xae);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lang {
    Rust,
    Python,
    R,
    Shell,
    Json,
    Toml,
    Yaml,
    C,
    Js,
    Sql,
    Plain,
}

/// 按文件名后缀判断语言；认不出来就纯文本（仍然不换行）
fn lang_of(name: &str) -> Lang {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => Lang::Rust,
        "py" | "pyw" => Lang::Python,
        "r" | "rmd" | "rscript" => Lang::R,
        "sh" | "bash" | "zsh" | "ksh" => Lang::Shell,
        "json" | "jsonl" => Lang::Json,
        "toml" => Lang::Toml,
        "yml" | "yaml" => Lang::Yaml,
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" => Lang::C,
        "js" | "jsx" | "ts" | "tsx" => Lang::Js,
        "sql" => Lang::Sql,
        _ => Lang::Plain,
    }
}

/// 说明用：给界面显示「当前用的什么高亮规则」
pub fn lang_label(name: &str) -> &'static str {
    match lang_of(name) {
        Lang::Rust => "Rust",
        Lang::Python => "Python",
        Lang::R => "R",
        Lang::Shell => "Shell",
        Lang::Json => "JSON",
        Lang::Toml => "TOML",
        Lang::Yaml => "YAML",
        Lang::C => "C/C++",
        Lang::Js => "JS/TS",
        Lang::Sql => "SQL",
        Lang::Plain => "Plain text",
    }
}

/// 大文件 / 未知后缀 = 不做着色
pub fn is_plain(name: &str, len: usize) -> bool {
    lang_of(name) == Lang::Plain || len > MAX_HIGHLIGHT_BYTES
}

fn keywords(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::Rust => &[
            "fn", "let", "mut", "pub", "use", "mod", "impl", "struct", "enum", "trait", "match",
            "if", "else", "for", "while", "loop", "return", "self", "const", "static", "where",
            "as", "in", "ref", "move", "async", "await", "true", "false", "break", "continue",
        ],
        Lang::Python => &[
            "def", "class", "import", "from", "as", "if", "elif", "else", "for", "while",
            "return", "yield", "try", "except", "finally", "with", "lambda", "pass", "break",
            "continue", "and", "or", "not", "in", "is", "None", "True", "False", "global",
        ],
        Lang::R => &[
            "function", "if", "else", "for", "while", "repeat", "return", "break", "next",
            "library", "require", "source", "TRUE", "FALSE", "NULL", "NA", "NaN", "Inf",
        ],
        Lang::Shell => &[
            "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "case",
            "esac", "function", "export", "local", "return", "source", "echo", "cd", "set",
            "unset", "exit",
        ],
        Lang::Json => &["true", "false", "null"],
        Lang::Toml => &["true", "false"],
        Lang::Yaml => &["true", "false", "null", "yes", "no", "on", "off"],
        Lang::C => &[
            "int", "char", "float", "double", "void", "struct", "enum", "union", "typedef",
            "const", "static", "extern", "return", "if", "else", "for", "while", "switch", "case",
            "break", "continue", "sizeof", "long", "short", "unsigned", "signed",
        ],
        Lang::Js => &[
            "function", "const", "let", "var", "if", "else", "for", "while", "return", "class",
            "new", "this", "import", "export", "from", "async", "await", "try", "catch", "true",
            "false", "null", "undefined", "of", "in",
        ],
        Lang::Sql => &[
            "select", "from", "where", "insert", "update", "delete", "create", "table", "join",
            "on", "group", "order", "by", "as", "and", "or", "not", "null", "limit", "distinct",
            "into", "values", "set", "drop", "alter", "having", "union", "case", "when", "then",
            "else", "end",
        ],
        Lang::Plain => &[],
    }
}

fn line_comment(lang: Lang) -> Option<&'static str> {
    match lang {
        Lang::Python | Lang::R | Lang::Shell | Lang::Toml | Lang::Yaml => Some("#"),
        Lang::Rust | Lang::C | Lang::Js => Some("//"),
        Lang::Sql => Some("--"),
        _ => None,
    }
}

fn has_block_comment(lang: Lang) -> bool {
    matches!(lang, Lang::Rust | Lang::C | Lang::Js)
}

/// 合并相邻同色区间，减少 LayoutJob 的 section 数量
fn push(out: &mut Vec<(usize, usize, Color32)>, s: usize, e: usize, c: Color32) {
    if s >= e {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.1 == s && last.2 == c {
            last.1 = e;
            return;
        }
    }
    out.push((s, e, c));
}

fn tokenize_line(
    line: &str,
    base: usize,
    lang: Lang,
    block: &mut bool,
    out: &mut Vec<(usize, usize, Color32)>,
) {
    let b = line.as_bytes();
    let kw = keywords(lang);
    let lc = line_comment(lang);
    let blk = has_block_comment(lang);
    let mut i = 0usize;
    let mut plain_from = 0usize;

    // 上一行留下的块注释：先一直吃到 */（或吃完整行）
    if *block {
        match line.find("*/") {
            Some(k) => {
                let e = k + 2;
                push(out, base, base + e, CMT);
                i = e;
                plain_from = e;
                *block = false;
            }
            None => {
                push(out, base, base + b.len(), CMT);
                return;
            }
        }
    }

    while i < b.len() {
        let c = b[i];
        // 中文等多字节字符：整字符跳过，别在 UTF-8 中间切片
        if c >= 0x80 {
            i += line[i..].chars().next().map(|ch| ch.len_utf8()).unwrap_or(1);
            continue;
        }

        // 引号字符串（不跨行）
        if c == b'"' || c == b'\'' {
            let q = c;
            let mut j = i + 1;
            while j < b.len() {
                if b[j] == b'\\' {
                    j = (j + 2).min(b.len());
                    continue;
                }
                if b[j] == q {
                    j += 1;
                    break;
                }
                if b[j] == b'\n' || b[j] == b'\r' {
                    break;
                }
                j += 1;
            }
            push(out, base + plain_from, base + i, TXT);
            push(out, base + i, base + j, STR);
            i = j;
            plain_from = j;
            continue;
        }

        // 行注释：从这里到行尾
        if let Some(prefix) = lc {
            if line[i..].starts_with(prefix) {
                push(out, base + plain_from, base + i, TXT);
                push(out, base + i, base + b.len(), CMT);
                return;
            }
        }

        // 块注释
        if blk && line[i..].starts_with("/*") {
            match line[i + 2..].find("*/") {
                Some(k) => {
                    let e = i + 2 + k + 2;
                    push(out, base + plain_from, base + i, TXT);
                    push(out, base + i, base + e, CMT);
                    i = e;
                    plain_from = e;
                    continue;
                }
                None => {
                    push(out, base + plain_from, base + i, TXT);
                    push(out, base + i, base + b.len(), CMT);
                    *block = true;
                    return;
                }
            }
        }

        // 数字（含小数、科学计数法）
        if c.is_ascii_digit() {
            let mut j = i + 1;
            while j < b.len()
                && (b[j].is_ascii_digit()
                    || b[j] == b'.'
                    || b[j] == b'_'
                    || b[j] == b'e'
                    || b[j] == b'E')
            {
                j += 1;
            }
            push(out, base + plain_from, base + i, TXT);
            push(out, base + i, base + j, NUM);
            i = j;
            plain_from = j;
            continue;
        }

        // 标识符：关键字 / 函数调用 / 普通
        if c.is_ascii_alphabetic() || c == b'_' {
            let mut j = i + 1;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let word = &line[i..j];
            let color = if kw.iter().any(|k| word.eq_ignore_ascii_case(k)) {
                KW
            } else if line[j..].trim_start().starts_with('(') {
                FN
            } else {
                TXT
            };
            if color != TXT {
                push(out, base + plain_from, base + i, TXT);
                push(out, base + i, base + j, color);
                plain_from = j;
            }
            i = j;
            continue;
        }

        // 操作符
        if b"=+-*/%<>&|!~^?:".contains(&c) {
            push(out, base + plain_from, base + i, TXT);
            push(out, base + i, base + i + 1, OP);
            plain_from = i + 1;
        }
        i += 1;
    }
    if plain_from < b.len() {
        push(out, base + plain_from, base + b.len(), TXT);
    }
}

/// 全文着色区间；保证首尾覆盖完整（拼回去必须等于原文）
fn spans(text: &str, lang: Lang) -> Vec<(usize, usize, Color32)> {
    if lang == Lang::Plain {
        // 未知后缀（CSV / HMP / txt …）整篇一个 section，排版最快
        return vec![(0, text.len(), TXT)];
    }
    let mut out = Vec::new();
    let mut block = false;
    let mut base = 0usize;
    for line in text.split_inclusive('\n') {
        tokenize_line(line, base, lang, &mut block, &mut out);
        base += line.len();
    }
    if out.is_empty() {
        push(&mut out, 0, text.len(), TXT);
    } else if let Some(last) = out.last() {
        let end = last.1;
        if end < text.len() {
            push(&mut out, end, text.len(), TXT);
        }
    }
    out
}

/// 给 TextEdit 用的 layouter：返回排版好的 galley。
/// `wrap_width` 故意忽略 —— 不换行，长行由外层 ScrollArea 横向滚动。
pub fn layout(ui: &Ui, text: &str, _wrap_width: f32, name: &str) -> Arc<Galley> {
    let font = FontId::monospace(13.0);
    let mut job = LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let fmt = |color: Color32| TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    if is_plain(name, text.len()) {
        job.append(text, 0.0, fmt(TXT));
    } else {
        for (s, e, c) in spans(text, lang_of(name)) {
            job.append(&text[s..e], 0.0, fmt(c));
        }
    }
    ui.fonts(|f| f.layout_job(job))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn colors(text: &str, file: &str) -> Vec<(String, Color32)> {
        spans(text, lang_of(file))
            .into_iter()
            .map(|(s, e, c)| (text[s..e].to_string(), c))
            .collect()
    }

    #[test]
    fn extension_picks_the_right_language() {
        assert_eq!(lang_of("main.rs"), Lang::Rust);
        assert_eq!(lang_of("plot.R"), Lang::R); // 大小写不敏感
        assert_eq!(lang_of("run.sh"), Lang::Shell);
        assert_eq!(lang_of("a.csv"), Lang::Plain);
        assert_eq!(lang_of("no_extension"), Lang::Plain);
        assert_eq!(lang_label("x.py"), "Python");
        assert!(is_plain("huge.py", MAX_HIGHLIGHT_BYTES + 1));
    }

    #[test]
    fn r_script_colors_comments_strings_and_keywords() {
        let src = "# 读基因型\nlibrary(data.table)\nx <- c(1, 2.5)\nmsg <- \"ok\"\n";
        let parts = colors(src, "script.R");
        assert_eq!(parts.iter().map(|(s, _)| s.as_str()).collect::<String>(), src);
        assert!(parts.iter().any(|(s, c)| s.starts_with("#") && *c == CMT));
        assert!(parts.iter().any(|(s, c)| s == "\"ok\"" && *c == STR));
        assert!(parts.iter().any(|(s, c)| s == "library" && *c == KW));
        assert!(parts.iter().any(|(s, c)| s == "1" && *c == NUM));
    }

    #[test]
    fn chinese_text_and_crlf_are_preserved() {
        let src = "# 中文注释\r\n名字 <- \"值\"\r\n";
        let parts = colors(src, "a.R");
        assert_eq!(parts.iter().map(|(s, _)| s.as_str()).collect::<String>(), src);
    }

    #[test]
    fn block_comment_can_span_lines() {
        let src = "fn main() { /* hi\nstill comment */ let x = 1; }";
        let parts = colors(src, "a.rs");
        assert_eq!(parts.iter().map(|(s, _)| s.as_str()).collect::<String>(), src);
        // 相邻同色区间会被合并，跨行的块注释是一整个 section
        assert!(parts
            .iter()
            .any(|(s, c)| s.contains("still comment */") && *c == CMT));
    }

    #[test]
    fn plain_file_is_one_run() {
        let src = "a,b,c\n1,2,3\n";
        assert_eq!(colors(src, "data.csv").len(), 1);
    }
}
