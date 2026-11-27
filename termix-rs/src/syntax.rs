//! 终端「叠加式」语法高亮
//!
//! 远端程序自己发的 ANSI 颜色（vim / htop / ls --color）完全保留不动；
//! 这里只给**没有自带颜色**的文字补一层语义色：命令、选项、字符串、
//! 路径、数字、日志级别、时间戳、IP / URL、注释、操作符。
//!
//! 输入是按终端列对齐的字符切片（宽字符的续列用 `'\0'` 占位，已有
//! ANSI 色的格子也用 `'\0'` 占位），输出同长度的「可选覆盖色」。
//! `term.rs::paint` 只对 `vt100::Color::Default` 前景色的格子取用，
//! 因此绝不会盖掉程序自己挑的颜色。
//!
//! 两种模式：
//! - 提示符行（`user@lab:~$ ...`、`-bash-5.2$ ...`、`>>> print(a)`）：
//!   提示符之后按 shell / REPL 语法走，第一个词是命令（管道 / `&&` /
//!   `;` 之后重新期待命令名），其余是参数。
//! - 其余行（程序输出、日志、cat 出来的文本）：按日志 / 文本语义走，
//!   只给明确的 token 上色，普通单词保持默认色，避免满屏花。
//!
//! 提示符识别放宽到 shell、Python / Node REPL，但保持克制：日志里的
//! `100%`、`# comment`、行中间的 `>>` 重定向都不能被当成提示符。

use egui::Color32;

/// 命令 / shell 关键字：紫
const CMD: Color32 = Color32::from_rgb(0xcb, 0xac, 0xff);
/// Python / JS / SQL 等语言关键字：亮蓝紫（和命令名略作区分）
const KW: Color32 = Color32::from_rgb(0xb9, 0xc8, 0xff);
/// 短选项 / 长选项：青
const FLAG: Color32 = Color32::from_rgb(0x8f, 0xdb, 0xff);
/// 引号字符串：绿
const STR: Color32 = Color32::from_rgb(0xae, 0xdd, 0x82);
/// 数字：橙
const NUM: Color32 = Color32::from_rgb(0xf2, 0xc4, 0x7d);
/// 路径：蓝
const PATH: Color32 = Color32::from_rgb(0x8f, 0xb3, 0xff);
/// 注释 / INFO / DEBUG：灰
const COMMENT: Color32 = Color32::from_rgb(0x76, 0x81, 0x99);
/// shell 操作符：粉
const OP: Color32 = Color32::from_rgb(0xff, 0x8c, 0xa2);
/// 时间戳：灰紫
const TIME: Color32 = Color32::from_rgb(0xb0, 0xa8, 0xd8);
/// ERROR / FATAL：红
const ERR: Color32 = Color32::from_rgb(0xff, 0x6b, 0x81);
/// WARN：黄
const WARN: Color32 = Color32::from_rgb(0xff, 0xdc, 0x8a);
/// OK / SUCCESS：绿
const OK: Color32 = Color32::from_rgb(0xae, 0xdd, 0x82);
/// IP / URL：青
const LINK: Color32 = Color32::from_rgb(0x8f, 0xdb, 0xff);

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t' || c == '\0'
}

/// 给 `[from, to)` 区间上色；占位列跳过，保持列对齐
fn fill(out: &mut [Option<Color32>], cells: &[char], from: usize, to: usize, color: Color32) {
    for i in from..to.min(out.len()) {
        if cells[i] != '\0' {
            out[i] = Some(color);
        }
    }
}

/// 找 shell 提示符结束位置（`$` / `#` / `%` 本身所在列）。
///
/// 除了经典的 `user@host:~$`，还得认 `-bash-5.2$`、`(base) $`、光秃秃的
/// `$ `；同时必须排除日志里的 `100%`、`# comment` 之类。取第一个匹配返回，
/// 不能取最右：命令里的 `# 注释` 会被当成 root 提示符，把整条命令吞掉。
fn prompt_end(cells: &[char]) -> Option<usize> {
    let n = cells.len();
    for i in 0..n {
        let c = cells[i];
        if !matches!(c, '$' | '#' | '%') {
            continue;
        }
        if i + 1 >= n || !is_blank(cells[i + 1]) {
            continue;
        }
        let lo = i.saturating_sub(64);
        let prev: String = cells[lo..i].iter().filter(|c| **c != '\0').collect();
        if looks_like_prompt(&prev, i, c) {
            return Some(i);
        }
    }
    None
}

/// `$` 前面那一截像不像提示符
fn looks_like_prompt(prev: &str, i: usize, c: char) -> bool {
    let t = prev.trim();
    // 经典 PS1：user@host:~、[root@lab dir]、/path:
    if t.contains('@') || t.contains('~') || t.ends_with(':') || t.ends_with(']') {
        return true;
    }
    if t.is_empty() {
        // 行首光秃秃的 "$ " 是合法 PS1；"# " 是注释、"% " 是百分号
        return c == '$' && i == 0;
    }
    // 单个短 token 也算：-bash-5.2 / sh / zsh / root / (base)
    // 纯数字（"50 %"）或含空格的日志文本一律排除
    !t.chars().any(char::is_whitespace)
        && t.len() <= 32
        && t.chars()
            .any(|c| c.is_alphabetic() || matches!(c, '-' | '_' | '.' | '[' | ']' | '(' | ')'))
}

/// Python / Node / irb 等 REPL 提示符：行首 `>>> `、`... `、`>> `、`> `。
/// 返回命令开始处。限制在行首附近，避免把输出里的 `> 引用` 误判。
fn repl_prompt(cells: &[char]) -> Option<usize> {
    let n = cells.len();
    let mut s = 0usize;
    while s < n && cells[s] == ' ' {
        s += 1;
    }
    if s > 4 {
        return None;
    }
    // 直接按列比较：cells 里可能混着 '\0' 占位（已带 ANSI 色的格子），
    // 拼成字符串再匹配会让列号错位
    let eq = |k: usize, c: char| s + k < n && cells[s + k] == c;
    let blank = |k: usize| s + k < n && is_blank(cells[s + k]);
    if eq(0, '>') && eq(1, '>') && eq(2, '>') && blank(3) {
        return Some(s + 3);
    }
    if eq(0, '.') && eq(1, '.') && eq(2, '.') && blank(3) {
        return Some(s + 3);
    }
    if eq(0, '>') && eq(1, '>') && blank(2) {
        return Some(s + 2);
    }
    if eq(0, '>') && blank(1) {
        return Some(s + 1);
    }
    None
}

/// 语言关键字 / 常用命令：给 REPL 与脚本行一点颜色，别让 `print` 白着
fn keyword(t: &str) -> Option<Color32> {
    const WORDS: &[&str] = &[
        // Python / 通用语言
        "print", "def", "class", "import", "from", "return", "yield", "if", "elif", "else",
        "for", "while", "in", "is", "not", "and", "or", "as", "with", "try", "except",
        "finally", "lambda", "pass", "break", "continue", "raise", "assert", "global",
        "nonlocal", "del", "True", "False", "None", "self", "len", "range", "open",
        "function", "const", "let", "var", "new", "await", "async", "export", "default",
        "SELECT", "FROM", "WHERE", "INSERT", "UPDATE", "DELETE",
        // 常用 shell 命令 / 解释器
        "cd", "ls", "pwd", "mkdir", "rm", "cp", "mv", "cat", "grep", "find", "sudo",
        "apt", "pip", "pip3", "conda", "git", "echo", "source", "python", "python3",
        "bash", "sh", "zsh", "vim", "top", "ps", "kill", "chmod", "chown", "tar",
        "curl", "wget", "ssh", "scp", "make", "gcc", "docker", "nvidia-smi", "systemctl",
    ];
    WORDS.contains(&t).then_some(KW)
}

/// 从 i 往前到 from 全是空白（用于判断行首注释）
fn blank_before(cells: &[char], i: usize, from: usize) -> bool {
    let mut j = i;
    while j > from {
        j -= 1;
        if !is_blank(cells[j]) {
            return false;
        }
    }
    true
}

/// shell 操作符：返回 (占用列数, 颜色)
fn operator(cells: &[char], i: usize) -> Option<(usize, Color32)> {
    let c = cells[i];
    if !matches!(c, '|' | '&' | ';' | '>' | '<' | '=' | '(' | ')' | '[' | ']' | '{' | '}') {
        return None;
    }
    let mut len = 1;
    if matches!(c, '|' | '&' | '>') && i + 1 < cells.len() && cells[i + 1] == c {
        len = 2;
    }
    Some((len, OP))
}

/// 一个普通 token 的结束位置（遇到空白 / 操作符 / 引号就停）
fn token_end(cells: &[char], i: usize, shell: bool) -> usize {
    let mut j = i;
    while j < cells.len() {
        let c = cells[j];
        // '=' 两种模式都断开：日志里 loss=0.4231 的数字才能单独着色；
        // text 模式不把它当操作符，单个 '=' 会自己成为一个不上色的 token。
        if is_blank(c) || matches!(c, '"' | '\'' | '`' | '=') {
            break;
        }
        if shell
            && matches!(c, '|' | '&' | ';' | '>' | '<' | '(' | ')' | ',' | '[' | ']' | '{' | '}')
        {
            break;
        }
        j += 1;
    }
    j.max(i + 1)
}

fn is_time(t: &str) -> bool {
    let b = t.as_bytes();
    // YYYY-MM-DD
    if t.len() == 10
        && b.get(4) == Some(&b'-')
        && b.get(7) == Some(&b'-')
        && t.chars().all(|c| c.is_ascii_digit() || c == '-')
    {
        return true;
    }
    // HH:MM / HH:MM:SS
    let parts: Vec<&str> = t.split(':').collect();
    (parts.len() == 2 || parts.len() == 3)
        && parts.iter().all(|p| {
            !p.is_empty() && p.len() <= 2 && p.chars().all(|c| c.is_ascii_digit())
        })
}

fn is_ip(t: &str) -> bool {
    let core = t.split(':').next().unwrap_or(t); // 允许带 :端口
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 4
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 3
                && p.chars().all(|c| c.is_ascii_digit())
                && p.parse::<u8>().is_ok()
        })
}

fn is_number(t: &str) -> bool {
    let s = t.trim_start_matches(|c| matches!(c, '+' | '-'));
    let clean = s.trim_end_matches(|c| matches!(c, '%' | ',' | ';' | ')' | ']'));
    !clean.is_empty()
        && clean.chars().any(|c| c.is_ascii_digit())
        && clean
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | '_' | 'x' | 'e' | 'E' | 'a'..='f' | 'A'..='F'))
}

fn is_path(t: &str) -> bool {
    t.len() > 2
        && t.contains('/')
        && t.chars().any(|c| c.is_alphabetic() || c == '.' || c == '_' || c == '~')
}

fn log_level(t: &str) -> Option<Color32> {
    let w = t.trim_end_matches(|c| matches!(c, ':' | ',' | ';' | ']' | ')' | '.' | '!'));
    match w.to_ascii_uppercase().as_str() {
        "ERROR" | "FATAL" | "FAILED" | "FAIL" | "EXCEPTION" | "TRACEBACK" | "PANIC"
        | "CRITICAL" | "ERR" | "DENIED" | "SEVERE" => Some(ERR),
        "WARN" | "WARNING" | "CAUTION" | "DEPRECATED" | "RETRY" => Some(WARN),
        "OK" | "SUCCESS" | "SUCCEEDED" | "PASS" | "PASSED" | "DONE" | "COMPLETE"
        | "COMPLETED" => Some(OK),
        "INFO" | "NOTE" | "DEBUG" | "TRACE" | "VERBOSE" => Some(COMMENT),
        _ => None,
    }
}

/// 判定一个普通 token 的颜色；认不出来就保持默认色（克制，别满屏花）
fn classify(cells: &[char], from: usize, to: usize, shell: bool) -> Option<Color32> {
    let tok: String = cells[from..to].iter().filter(|c| **c != '\0').collect();
    if tok.is_empty() {
        return None;
    }
    // -1 / -0.5 是数字，不是选项
    let dash_number = tok.starts_with('-')
        && tok.chars().nth(1).map(|c| c.is_ascii_digit()).unwrap_or(false);
    // 只有 shell 命令行里的 -x / --foo 才是选项。程序输出里以 - 开头的
    // 往往是 ls -l 权限串（-rw-r--r--）、分隔线或负数，染成选项色会误导。
    if shell
        && (tok.starts_with("--") || (tok.starts_with('-') && tok.len() > 1))
        && !dash_number
    {
        return Some(FLAG);
    }
    // 语言关键字只在命令行 / REPL 行里染，普通输出里满屏蓝紫会很吵
    if shell {
        if let Some(c) = keyword(&tok) {
            return Some(c);
        }
    }
    if tok.starts_with("http://") || tok.starts_with("https://") || tok.starts_with("ftp://") {
        return Some(LINK);
    }
    if is_ip(&tok) {
        return Some(LINK);
    }
    if is_time(&tok) {
        return Some(TIME);
    }
    if let Some(c) = log_level(&tok) {
        return Some(c);
    }
    if is_path(&tok) {
        return Some(PATH);
    }
    if is_number(&tok) {
        return Some(NUM);
    }
    None
}

/// 主入口：返回与输入等长、按终端列对齐的覆盖色
pub fn highlight(cells: &[char]) -> Vec<Option<Color32>> {
    let n = cells.len();
    let mut out = vec![None; n];
    // shell 提示符优先；认不出来再看是不是 REPL 提示符（>>> / ... / >）
    let (shell, start) = match prompt_end(cells) {
        Some(p) => (true, p + 1),
        None => match repl_prompt(cells) {
            Some(s) => (true, s),
            None => (false, 0),
        },
    };

    let mut i = start;
    let mut expect_cmd = shell;
    while i < n {
        let c = cells[i];
        if is_blank(c) {
            i += 1;
            continue;
        }

        // shell 操作符（text 模式不染，日志里的 = 不当操作符）
        if shell {
            if let Some((len, color)) = operator(cells, i) {
                fill(&mut out, cells, i, i + len, color);
                if matches!(c, '|' | '&' | ';') {
                    expect_cmd = true;
                }
                i += len;
                continue;
            }
        }

        // 注释：shell 里 # 前是空白即可；文本行要求 # 在行首
        if c == '#' {
            let is_comment = if shell {
                i > start && is_blank(cells[i - 1])
            } else {
                blank_before(cells, i, start)
            };
            if is_comment {
                fill(&mut out, cells, i, n, COMMENT);
                break;
            }
        }

        // 引号字符串（含反引号）
        if matches!(c, '"' | '\'' | '`') {
            let mut j = i + 1;
            while j < n && cells[j] != c && cells[j] != '\0' {
                j += 1;
            }
            if j < n && cells[j] == c {
                j += 1;
            }
            fill(&mut out, cells, i, j, STR);
            expect_cmd = false;
            i = j;
            continue;
        }

        // 普通 token
        let end = token_end(cells, i, shell);
        if expect_cmd {
            fill(&mut out, cells, i, end, CMD);
            expect_cmd = false;
        } else if let Some(color) = classify(cells, i, end, shell) {
            fill(&mut out, cells, i, end, color);
        }
        i = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    /// 找子串首次出现的**列**（按 char 计数，中文串也能对上 cells 下标）
    fn at(s: &str, sub: &str) -> usize {
        let byte = s.find(sub).unwrap_or_else(|| panic!("{s:?} 里找不到 {sub:?}"));
        s[..byte].chars().count()
    }

    #[test]
    fn shell_line_colors_command_flag_path_string_number() {
        let s = "user@lab:~$ python train.py --epochs 50 -o \"run.log\" 2>&1";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[at(s, "python")], Some(CMD));
        assert_eq!(c[at(s, "--epochs")], Some(FLAG));
        assert_eq!(c[at(s, "50")], Some(NUM));
        assert_eq!(c[at(s, "-o")], Some(FLAG));
        assert_eq!(c[at(s, "\"run.log\"")], Some(STR));
        assert_eq!(c[at(s, ">")], Some(OP), "重定向是 shell 操作符");
        // 提示符本身不着色，普通文件名 train.py 保持默认
        assert_eq!(c[0], None);
        assert_eq!(c[at(s, "train.py")], None);
    }

    #[test]
    fn root_hash_prompt_is_not_a_comment() {
        let s = "root@lab:~# ls -la /data";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[at(s, "ls")], Some(CMD), "# 提示符后仍要按命令解析");
        assert_eq!(c[at(s, "/data")], Some(PATH));
        assert_eq!(c[at(s, "root@")], None, "提示符不该被染成注释灰");
    }

    #[test]
    fn inline_comment_and_pipe_reset_command() {
        let s = "lab:~$ echo hi # note | grep -n hi";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[at(s, "echo")], Some(CMD));
        // `# note | grep -n hi` 整段是注释，不该再把 grep 当命令
        assert_eq!(c[at(s, "# note")], Some(COMMENT));
        assert_eq!(c[at(s, "grep")], Some(COMMENT));
    }

    #[test]
    fn pipe_starts_a_new_command() {
        let s = "lab:~$ cat a.log | grep ERROR";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[at(s, "cat")], Some(CMD));
        assert_eq!(c[at(s, "grep")], Some(CMD), "管道后重新期待命令名");
        assert_eq!(c[at(s, "|")], Some(OP));
    }

    #[test]
    fn log_line_colors_levels_time_ip_and_number() {
        let s = "2026-11-26 14:32:10 ERROR 10.0.1.23 retry 3/5 loss=0.4231";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[at(s, "2026-11-26")], Some(TIME));
        assert_eq!(c[at(s, "14:32:10")], Some(TIME));
        assert_eq!(c[at(s, "ERROR")], Some(ERR));
        assert_eq!(c[at(s, "10.0.1.23")], Some(LINK));
        assert_eq!(c[at(s, "0.4231")], Some(NUM));
        assert_eq!(c[at(s, "2026-11-26") + 1], Some(TIME));
    }

    #[test]
    fn log_levels_warn_ok_info() {
        let s = "WARN disk almost full; OK saved; INFO done";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[at(s, "WARN")], Some(WARN));
        assert_eq!(c[at(s, "OK")], Some(OK));
        assert_eq!(c[at(s, "INFO")], Some(COMMENT));
    }

    #[test]
    fn hash_comment_line_is_grey() {
        let s = "# 这是一行注释 export PATH=/opt/bin:$PATH";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c[0], Some(COMMENT));
        assert_eq!(c[at(s, "/opt/bin")], Some(COMMENT));
    }

    #[test]
    fn placeholders_keep_alignment_and_are_never_colored() {
        // 模拟：宽字符占两列 + 已有 ANSI 色的格子，都用 '\0' 占位
        let s = "\0\0ls \0\0-x";
        let cells = line(s);
        let c = highlight(&cells);
        assert_eq!(c.len(), cells.len());
        assert_eq!(c[0], None, "占位列不能被染色");
        assert_eq!(c[1], None, "占位列不能被染色");
        assert_eq!(c[2], None, "非提示符行的普通单词保持默认色");
        assert_eq!(c[7], None, "程序输出里的 -x 不当选项染色");
    }

    #[test]
    fn ls_long_listing_permissions_are_not_treated_as_flags() {
        let s = "-rw-r--r-- 1 root root 2048 Nov 26 14:31 config.yaml";
        let c = highlight(&line(s));
        assert_eq!(c[0], None, "权限串不该被当成命令行选项");
        assert_eq!(c[at(s, "2048")], Some(NUM));
    }

    #[test]
    fn plain_text_stays_mostly_default() {
        let s = "a normal sentence with several ordinary words";
        let c = highlight(&line(s));
        assert!(c.iter().all(|x| x.is_none()), "普通单词不该被染色");
    }

    #[test]
    fn empty_line() {
        let c = highlight(&[]);
        assert!(c.is_empty());
    }

    // —— 真实登录场景：Python REPL / 简版 PS1 ——
    // 用户反馈「print 语句是白色的」：早先只认 user@host:~$ 这类提示符，
    // `>>> ` 和 `-bash-5.2$ ` 都落到普通文本分支，命令一个色都不上。

    #[test]
    fn python_repl_prompt_colors_command_string_and_operator() {
        let s = ">>> a = \"1\"";
        let c = highlight(&line(s));
        assert_eq!(c[at(s, "a")], Some(CMD), "REPL 输入行第一个词按命令染");
        assert_eq!(c[at(s, "=")], Some(OP));
        assert_eq!(c[at(s, "\"1\"")], Some(STR));
    }

    #[test]
    fn python_print_call_is_colored() {
        let s = ">>> print(a)";
        let c = highlight(&line(s));
        assert_eq!(c[at(s, "print")], Some(CMD), "print 不能再是白的");
        assert_eq!(c[at(s, "(")], Some(OP), "调用括号按操作符染");
    }

    #[test]
    fn keyword_in_argument_position_is_colored() {
        let s = ">>> x = print(a)";
        let c = highlight(&line(s));
        assert_eq!(c[at(s, "print")], Some(KW), "非命令位置的关键字单独着色");
    }

    #[test]
    fn python_continuation_prompt_is_recognized() {
        let s = "... print(a)";
        let c = highlight(&line(s));
        assert_eq!(c[at(s, "print")], Some(CMD));
    }

    #[test]
    fn bash_version_prompt_is_recognized() {
        let s = "-bash-5.2$ python train.py";
        let c = highlight(&line(s));
        assert_eq!(c[at(s, "python")], Some(CMD));
        assert_eq!(c[at(s, "train.py")], None);
    }

    #[test]
    fn bare_dollar_prompt_is_recognized() {
        let s = "$ ls -la /tmp";
        let c = highlight(&line(s));
        assert_eq!(c[at(s, "ls")], Some(CMD));
        assert_eq!(c[at(s, "-la")], Some(FLAG));
        assert_eq!(c[at(s, "/tmp")], Some(PATH));
    }

    #[test]
    fn percent_and_hash_in_log_are_not_prompts() {
        let s = "50 % done # note";
        let c = highlight(&line(s));
        assert_ne!(c[at(s, "done")], Some(CMD), "日志里的 % 不能被当提示符");
        assert_eq!(c[at(s, "# note")], None, "行中间的 # 不是行首注释，不该整段染灰");
    }

    #[test]
    fn redirect_arrow_in_middle_is_not_a_repl_prompt() {
        let s = "cat a.log >> out.txt";
        let c = highlight(&line(s));
        assert!(c.iter().all(|x| x.is_none()), "普通输出行中间的 >> 不该触发 REPL 解析");
    }
}
