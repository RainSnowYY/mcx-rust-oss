//! Zero-allocation borrowed slash-command parser (`enum SlashCmd<'a>`) and invisible-char cleaner.

/// Borrowed parsed representation of user input commands (zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCmd<'a> {
    Exit,
    Help,
    Status,
    Doctor,
    Diff,
    Compact,
    Clear,
    Jobs(&'a str),
    Undo,
    Copy,
    Mouse,
    Shell(&'a str),
    Skill(&'a str),
    Key(&'a str),
    Url(&'a str),
    Cd(&'a str),
    Model(&'a str),
    Effort(&'a str),
    Mode(&'a str),
    Computer(&'a str),
    Resume(&'a str),
    Unknown(&'a str),
}

/// Parse a trimmed, invisible-stripped input line into a `SlashCmd<'a>`, or `None` for normal prompts.
pub fn parse_slash(line: &str) -> Option<SlashCmd<'_>> {
    if line.is_empty() {
        return None;
    }
    if line == "?" {
        return Some(SlashCmd::Help);
    }
    if let Some(rest) = line.strip_prefix('!') {
        return Some(SlashCmd::Shell(rest.trim_start_matches('!').trim()));
    }
    if !line.starts_with('/') {
        return None;
    }
    let (cmd, arg) = match line.find(' ') {
        Some(idx) => (&line[..idx], line[idx + 1..].trim()),
        None => (line, ""),
    };
    if let Some(rest) = cmd.strip_prefix("/cd") {
        if rest.starts_with(['"', '\'']) {
            let full_arg = line["/cd".len()..].trim();
            return Some(SlashCmd::Cd(full_arg));
        }
    }
    Some(match cmd {
        "/exit" | "/quit" => SlashCmd::Exit,
        "/help" | "/?" => SlashCmd::Help,
        "/status" => SlashCmd::Status,
        "/doctor" => SlashCmd::Doctor,
        "/diff" => SlashCmd::Diff,
        "/compact" => SlashCmd::Compact,
        "/clear" => SlashCmd::Clear,
        "/jobs" => SlashCmd::Jobs(arg),
        "/undo" => SlashCmd::Undo,
        "/copy" => SlashCmd::Copy,
        "/mouse" => SlashCmd::Mouse,
        "/skill" => SlashCmd::Skill(arg),
        "/key" => SlashCmd::Key(arg),
        "/url" | "/gateway" | "/baseurl" => SlashCmd::Url(arg),
        "/cd" => SlashCmd::Cd(arg),
        "/model" => SlashCmd::Model(arg),
        "/effort" => SlashCmd::Effort(arg),
        "/mode" => SlashCmd::Mode(arg),
        "/yolo" => SlashCmd::Mode("yolo"),
        "/ask" => SlashCmd::Mode("ask"),
        "/computer" => SlashCmd::Computer(arg),
        "/resume" => SlashCmd::Resume(arg),
        other => SlashCmd::Unknown(other),
    })
}

/// Remove zero-width / invisible / bidi formatting characters that terminals, IMEs,
/// and Windows Explorer Properties copy-path dialogs inject.
pub fn strip_invisible(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
                    | '\u{00AD}'
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_slash_and_bang_commands_zero_copy() {
        assert_eq!(parse_slash("/status"), Some(SlashCmd::Status));
        assert_eq!(parse_slash("/diff"), Some(SlashCmd::Diff));
        assert_eq!(parse_slash("?"), Some(SlashCmd::Help));
        assert_eq!(
            parse_slash("!git status"),
            Some(SlashCmd::Shell("git status"))
        );
        assert_eq!(
            parse_slash("/model deepseek-chat"),
            Some(SlashCmd::Model("deepseek-chat"))
        );
        assert_eq!(
            parse_slash("/jobs logs job-1"),
            Some(SlashCmd::Jobs("logs job-1"))
        );
        assert_eq!(parse_slash("/nope"), Some(SlashCmd::Unknown("/nope")));
        assert_eq!(
            parse_slash(r#"/cd"C:\Users\demo\my proj""#),
            Some(SlashCmd::Cd(r#""C:\Users\demo\my proj""#))
        );
        assert_eq!(
            parse_slash("/url https://api.deepseek.com/v1"),
            Some(SlashCmd::Url("https://api.deepseek.com/v1"))
        );
        assert_eq!(parse_slash("普通对话"), None);
    }

    #[test]
    fn strips_zero_width_characters() {
        assert_eq!(strip_invisible("/status\u{200b}"), "/status");
        assert_eq!(strip_invisible("\u{202a}C:\\proj"), "C:\\proj");
        assert_eq!(strip_invisible("\u{feff}/help"), "/help");
        assert_eq!(strip_invisible("a\u{2060}b"), "ab");
        assert_eq!(strip_invisible("普通文本"), "普通文本");
    }
}
