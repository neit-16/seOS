//! Command lines: pipelines `|`, redirections `>`, `>>`, `<`, `2>`, and lists joined by
//! `;`, `&&`, `||`. Quotes, backslash, `$VAR`, `${VAR}`, `$?` and `#` comments as in other shells.
//! No job control (`&`), no `if`/`for` (out of scope until later).

use alloc::string::String;
use alloc::vec::Vec;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Command {
    pub argv: Vec<String>,
    pub stdin: Option<String>,
    /// The file, and whether to append (`>>`).
    pub stdout: Option<(String, bool)>,
    pub stderr: Option<String>,
}

/// One or more commands joined by `|`.
pub type Pipeline = Vec<Command>;

/// When the pipeline that follows runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Then {
    /// `;` or the end of the line: always.
    Always,
    /// `&&`: if this pipeline succeeded.
    IfOk,
    /// `||`: if it failed.
    IfFailed,
    /// `&` (`split_list` only): this pipeline runs in the background; the next
    /// always runs.
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    UnterminatedQuote,
    /// A redirection without a file name after it.
    MissingFile(&'static str),
    /// An operator with no command before or after it.
    MissingCommand(&'static str),
    /// `&` alone: running in the background is not supported.
    Background,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Word(String),
    Op(&'static str),
}

const OPS: [&str; 8] = ["||", "&&", ">>", "2>", "|", ">", "<", ";"];

fn variable<'a>(chars: &mut core::iter::Peekable<core::str::Chars<'a>>) -> Option<String> {
    let mut name = String::new();
    match chars.peek() {
        Some('?') => {
            chars.next();
            return Some("?".into());
        }
        Some('{') => {
            chars.next();
            for c in chars.by_ref() {
                if c == '}' {
                    return Some(name);
                }
                name.push(c);
            }
            return Some(name);
        }
        _ => {}
    }
    while let Some(&c) = chars.peek() {
        if c == '_' || c.is_ascii_alphanumeric() && !(name.is_empty() && c.is_ascii_digit()) {
            name.push(c);
            chars.next();
        } else {
            break;
        }
    }
    (!name.is_empty()).then_some(name)
}

fn tokenize(line: &str, var: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Token>, ParseError> {
    let mut tokens = Vec::new();
    let (mut word, mut in_word, mut quote) = (String::new(), false, None::<char>);
    let mut chars = line.chars().peekable();
    let end_word = |tokens: &mut Vec<Token>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            tokens.push(Token::Word(core::mem::take(word)));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('\''), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (_, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
                in_word = true;
            }
            (_, '$') => match variable(&mut chars) {
                Some(name) => {
                    let value = var(&name).unwrap_or_default();
                    // An unquoted variable that is empty or unset makes no word, as in sh.
                    in_word |= quote.is_some() || !value.is_empty();
                    word.push_str(&value);
                }
                None => {
                    word.push('$');
                    in_word = true;
                }
            },
            (Some(_), c) => word.push(c),
            (None, '#') if !in_word => break,
            (None, c) if c.is_whitespace() => end_word(&mut tokens, &mut word, &mut in_word),
            (None, '&') if chars.peek() != Some(&'&') => return Err(ParseError::Background),
            (None, c) => {
                let next = chars.peek().copied();
                let op = OPS.iter().copied().find(|op| {
                    let mut o = op.chars();
                    o.next() == Some(c)
                        && o.next().is_none_or(|second| Some(second) == next)
                        // `2>` only where a word starts: `a2>b` is the word "a2" then `>`.
                        && (*op != "2>" || !in_word)
                });
                match op {
                    Some(op) => {
                        end_word(&mut tokens, &mut word, &mut in_word);
                        if op.len() == 2 {
                            chars.next();
                        }
                        tokens.push(Token::Op(op));
                    }
                    None => {
                        word.push(c);
                        in_word = true;
                    }
                }
            }
        }
    }
    if quote.is_some() {
        return Err(ParseError::UnterminatedQuote);
    }
    end_word(&mut tokens, &mut word, &mut in_word);
    Ok(tokens)
}

/// Splits a line at the top-level `;`, `&`, `&&` and `||` (outside quotes, before a `#` comment),
/// without expanding anything, so that each part can be parsed when it runs: in
/// `export A=1; echo $A`, `$A` must see the export. Empty parts are dropped.
pub fn split_list(line: &str) -> Vec<(&str, Then)> {
    let mut out = Vec::new();
    let (mut start, mut quote, mut escaped, mut word_start) = (0, None::<char>, false, true);
    let bytes = line.as_bytes();
    let mut i = 0;
    fn push<'a>(out: &mut Vec<(&'a str, Then)>, part: &'a str, then: Then) {
        if !part.trim().is_empty() {
            out.push((part, then));
        }
    }
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        if escaped {
            escaped = false;
        } else if quote.is_some() {
            if Some(c as char) == quote {
                quote = None;
            } else if c == b'\\' && quote == Some('"') {
                escaped = true;
            }
        } else {
            match (c, next) {
                (b'\\', _) => escaped = true,
                (b'\'' | b'"', _) => quote = Some(c as char),
                (b'#', _) if word_start => {
                    push(&mut out, &line[start..i], Then::Always);
                    return out;
                }
                (b';', _) => {
                    push(&mut out, &line[start..i], Then::Always);
                    start = i + 1;
                }
                (b'&', Some(b'&')) | (b'|', Some(b'|')) => {
                    let then = if c == b'&' {
                        Then::IfOk
                    } else {
                        Then::IfFailed
                    };
                    push(&mut out, &line[start..i], then);
                    i += 1;
                    start = i + 1;
                }
                // `2>&1` is not `&`; neither is `>&`.
                (b'&', _) if i == 0 || bytes[i - 1] != b'>' => {
                    push(&mut out, &line[start..i], Then::Background);
                    start = i + 1;
                }
                _ => {}
            }
        }
        word_start = c.is_ascii_whitespace() || matches!(c, b';' | b'|' | b'&');
        i += 1;
    }
    push(&mut out, &line[start..], Then::Always);
    out
}

/// Parses a command line; `var` gives the value of `$NAME` (and `$?` as `"?"`). An empty line
/// gives an empty list.
pub fn parse(
    line: &str,
    var: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<(Pipeline, Then)>, ParseError> {
    let mut out: Vec<(Pipeline, Then)> = Vec::new();
    let mut pipeline: Pipeline = Vec::new();
    let mut cmd = Command::default();
    let mut tokens = tokenize(line, var)?.into_iter();
    // Ends the current command; `op` is the operator that ended it, for error messages.
    let finish_cmd = |pipeline: &mut Pipeline, cmd: &mut Command, op: &'static str| {
        if cmd.argv.is_empty() {
            return Err(ParseError::MissingCommand(op));
        }
        pipeline.push(core::mem::take(cmd));
        Ok(())
    };
    while let Some(t) = tokens.next() {
        match t {
            Token::Word(w) => cmd.argv.push(w),
            Token::Op(op @ (">" | ">>" | "<" | "2>")) => {
                let Some(Token::Word(file)) = tokens.next() else {
                    return Err(ParseError::MissingFile(op));
                };
                match op {
                    ">" => cmd.stdout = Some((file, false)),
                    ">>" => cmd.stdout = Some((file, true)),
                    "<" => cmd.stdin = Some(file),
                    _ => cmd.stderr = Some(file),
                }
            }
            Token::Op("|") => finish_cmd(&mut pipeline, &mut cmd, "|")?,
            Token::Op(op) => {
                let then = match op {
                    "&&" => Then::IfOk,
                    "||" => Then::IfFailed,
                    _ => Then::Always,
                };
                if cmd.argv.is_empty() && pipeline.is_empty() && op == ";" {
                    continue; // `;;` or a leading `;`: nothing to run
                }
                finish_cmd(&mut pipeline, &mut cmd, op)?;
                out.push((core::mem::take(&mut pipeline), then));
            }
        }
    }
    if !cmd.argv.is_empty() {
        pipeline.push(cmd);
    } else if !pipeline.is_empty() {
        return Err(ParseError::MissingCommand("|"));
    } else if cmd.stdin.is_some() || cmd.stdout.is_some() || cmd.stderr.is_some() {
        return Err(ParseError::MissingCommand(">"));
    }
    if !pipeline.is_empty() {
        out.push((pipeline, Then::Always));
    } else if let Some((_, then)) = out.last()
        && *then != Then::Always
    {
        return Err(ParseError::MissingCommand(if *then == Then::IfOk {
            "&&"
        } else {
            "||"
        }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn vars(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/home".into()),
            "?" => Some("1".into()),
            _ => None,
        }
    }

    fn argv(c: &Command) -> Vec<&str> {
        c.argv.iter().map(String::as_str).collect()
    }

    #[test]
    fn pipelines_and_redirections() {
        let r = parse("cat big.txt | grep x | wc -l > n.txt 2> err", &vars).unwrap();
        assert_eq!(r.len(), 1);
        let (p, then) = &r[0];
        assert_eq!(*then, Then::Always);
        assert_eq!(p.len(), 3);
        assert_eq!(argv(&p[0]), vec!["cat", "big.txt"]);
        assert_eq!(argv(&p[2]), vec!["wc", "-l"]);
        assert_eq!(p[2].stdout, Some(("n.txt".into(), false)));
        assert_eq!(p[2].stderr, Some("err".into()));
        let r = parse("sort<in >>out", &vars).unwrap();
        assert_eq!(r[0].0[0].stdin, Some("in".into()));
        assert_eq!(r[0].0[0].stdout, Some(("out".into(), true)));
        // `2>` only at the start of a word.
        let r = parse("echo a2>b", &vars).unwrap();
        assert_eq!(argv(&r[0].0[0]), vec!["echo", "a2"]);
    }

    #[test]
    fn lists() {
        let r = parse("a && b || c; d", &vars).unwrap();
        let thens: Vec<Then> = r.iter().map(|(_, t)| *t).collect();
        assert_eq!(
            thens,
            vec![Then::IfOk, Then::IfFailed, Then::Always, Then::Always]
        );
        assert_eq!(argv(&r[3].0[0]), vec!["d"]);
        assert_eq!(parse("a;", &vars).unwrap().len(), 1);
        assert_eq!(parse("  ", &vars).unwrap().len(), 0);
        assert_eq!(parse("# only a comment", &vars).unwrap().len(), 0);
    }

    #[test]
    fn quotes_and_variables() {
        let r = parse(
            r#"echo "$HOME/x" '$HOME' a\ b $? $NOPE "${HOME}y" | cat"#,
            &vars,
        )
        .unwrap();
        assert_eq!(
            argv(&r[0].0[0]),
            vec!["echo", "/home/x", "$HOME", "a b", "1", "/homey"]
        );
        let r = parse("echo 'a | b' \"c > d\"", &vars).unwrap();
        assert_eq!(argv(&r[0].0[0]), vec!["echo", "a | b", "c > d"]);
        assert_eq!(
            argv(&parse("echo $", &vars).unwrap()[0].0[0]),
            vec!["echo", "$"]
        );
    }

    #[test]
    fn splits_lists_without_expanding() {
        let parts = split_list("export A=1; echo \"a;b\" && x || y # c; d");
        let text: Vec<&str> = parts.iter().map(|(t, _)| t.trim()).collect();
        assert_eq!(text, vec!["export A=1", "echo \"a;b\"", "x", "y"]);
        let thens: Vec<Then> = parts.iter().map(|(_, t)| *t).collect();
        assert_eq!(
            thens,
            vec![Then::Always, Then::IfOk, Then::IfFailed, Then::Always]
        );
        assert_eq!(split_list("a | b").len(), 1);
        assert_eq!(split_list(" ; ;").len(), 0);
        assert_eq!(split_list("echo a\\;b")[0].0, "echo a\\;b");
        let bg = split_list("httpd 8000 & fetch x");
        assert_eq!(bg.len(), 2);
        assert_eq!(bg[0], ("httpd 8000 ", Then::Background));
        assert_eq!(bg[1].1, Then::Always);
        assert_eq!(split_list("a && b")[0].1, Then::IfOk);
        assert_eq!(split_list("echo '&'").len(), 1);
    }

    #[test]
    fn errors() {
        assert_eq!(parse("echo \"x", &vars), Err(ParseError::UnterminatedQuote));
        assert_eq!(parse("cat >", &vars), Err(ParseError::MissingFile(">")));
        assert_eq!(parse("| wc", &vars), Err(ParseError::MissingCommand("|")));
        assert_eq!(parse("ls |", &vars), Err(ParseError::MissingCommand("|")));
        assert_eq!(parse("ls &&", &vars), Err(ParseError::MissingCommand("&&")));
        assert_eq!(parse("spin &", &vars), Err(ParseError::Background));
    }

    #[test]
    fn garbage_never_panics() {
        let mut x: u32 = 7;
        for _ in 0..2000 {
            let line: String = (0..40)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    b"ab |&;<>2$'\"\\{}#?"[(x >> 16) as usize % 17] as char
                })
                .collect();
            let _ = parse(&line, &vars);
        }
    }
}
