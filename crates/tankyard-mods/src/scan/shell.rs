//! Recognize complete command forms in string literals. These are evidence
//! about the contents of a string, independent of whether Lua uses it as code.
use super::Category;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Pipe,
    Sequence,
}

#[derive(Default)]
pub(super) struct Evidence {
    pub pipeline: bool,
    pub download: bool,
    pub command: Option<(&'static str, Category)>,
}

/// A deliberately small command grammar. Quotes and backslash escapes keep
/// their contents in a word, only a single unquoted pipe connects stages, and
/// redirections are tracked separately from arguments. Dynamic shell words
/// are not expanded. The review never invokes an interpreter.
pub(super) fn analyze(text: &str) -> Evidence {
    let text = text.trim();
    if text.len() > 8192 || text.is_empty() {
        return Evidence::default();
    }
    let mut words: Vec<&str> = Vec::new();
    let mut redirect = false;
    let mut stdin = false;
    let mut stdout = false;
    let mut incoming = Link::Sequence;
    let mut previous_writes = false;
    let mut evidence = Evidence::default();
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            ' ' | '\t' | '\r' => continue,
            '#' => {
                while chars.peek().is_some_and(|(_, c)| *c != '\n') {
                    chars.next();
                }
                continue;
            }
            '<' | '>' => {
                // An attached descriptor (2>file) belongs to the
                // redirection, not to the command's arguments.
                let descriptor = words.last().copied().filter(|word| {
                    word.as_bytes().as_ptr_range().end == text[at..].as_ptr()
                        && word.bytes().all(|b| b.is_ascii_digit())
                });
                if descriptor.is_some() {
                    words.pop();
                }
                if c == '<' {
                    stdin |= descriptor.is_none_or(|fd| fd == "0");
                } else {
                    stdout |= descriptor.is_none_or(|fd| fd == "1");
                }
                while chars
                    .peek()
                    .is_some_and(|(_, next)| *next == c || *next == '&')
                {
                    chars.next();
                }
                redirect = true;
            }
            '|' | '&' | ';' | '\n' => {
                if c == '\n' && words.is_empty() && incoming == Link::Pipe {
                    continue;
                }
                let doubled = chars.next_if(|(_, next)| *next == c && matches!(c, '|' | '&'));
                if redirect || (words.is_empty() && matches!(c, '|' | '&')) {
                    return Evidence::default();
                }
                stage(
                    &words,
                    incoming == Link::Pipe && previous_writes && !stdin,
                    &mut evidence,
                );
                previous_writes = !stdout
                    && command(&words).is_some_and(|(name, args)| {
                        producer(name, args)
                            || (incoming == Link::Pipe && previous_writes && filter(name))
                    });
                incoming = if c == '|' && doubled.is_none() {
                    // |& also passes the producer's output to the next stage.
                    chars.next_if(|(_, next)| *next == '&');
                    Link::Pipe
                } else {
                    Link::Sequence
                };
                words.clear();
                stdin = false;
                stdout = false;
            }
            _ => {
                let mut quote = None;
                let mut ch = c;
                loop {
                    match (quote, ch) {
                        (Some('\''), '\'') | (Some('"'), '"') => quote = None,
                        (None, '\'' | '"') => quote = Some(ch),
                        (None | Some('"'), '\\') if chars.next().is_none() => {
                            return Evidence::default();
                        }
                        _ => {}
                    }
                    let Some(&(_, next)) = chars.peek() else {
                        break;
                    };
                    if quote.is_none() && (next.is_ascii_whitespace() || "|&;<>".contains(next)) {
                        break;
                    }
                    ch = next;
                    chars.next();
                }
                if quote.is_some() {
                    return Evidence::default();
                }
                if !redirect {
                    let end = chars.peek().map_or(text.len(), |(at, _)| *at);
                    words.push(&text[at..end]);
                }
                redirect = false;
            }
        }
    }
    if redirect || (words.is_empty() && incoming == Link::Pipe) {
        return Evidence::default();
    }
    stage(
        &words,
        incoming == Link::Pipe && previous_writes && !stdin,
        &mut evidence,
    );
    evidence
}

fn unquote(word: &str) -> &str {
    for quote in ['\'', '"'] {
        if let Some(value) = word
            .strip_prefix(quote)
            .and_then(|word| word.strip_suffix(quote))
            && !value.contains(quote)
        {
            return value;
        }
    }
    word
}

fn executable(word: &str) -> Option<&str> {
    let word = unquote(word);
    if word.contains("://") {
        return None;
    }
    let name = word.rsplit(['/', '\\']).next()?;
    (!name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)))
    .then_some(name)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let mut bytes = name.bytes();
        bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

fn command<'a, 'b>(mut words: &'b [&'a str]) -> Option<(&'a str, &'b [&'a str])> {
    while let Some((&first, rest)) = words.split_first() {
        words = rest;
        if assignment(first) {
            continue;
        }
        let name = executable(first)?;
        if matches!(name, "env" | "exec" | "command") {
            if words.first() == Some(&"--") {
                words = &words[1..];
            }
            continue;
        }
        return Some((name, words));
    }
    None
}

fn shell(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash" | "dash" | "ash" | "zsh" | "ksh" | "fish"
    )
}

fn shell_from_stdin(args: &[&str]) -> bool {
    // With no script argument the shell reads stdin. -s can supply positional
    // arguments. -c uses its own command string instead of the input pipe.
    let mut stdin = false;
    let mut flags = true;
    for arg in args.iter().map(|word| unquote(word)) {
        if flags && arg == "--" {
            flags = false;
        } else if flags && arg == "--stdin" {
            stdin = true;
        } else if flags && let Some(options) = arg.strip_prefix('-') {
            if options.is_empty() || !options.bytes().all(|b| b"seulxvfnim".contains(&b)) {
                return false;
            }
            stdin |= options.contains('s');
        } else {
            return stdin;
        }
    }
    true
}

fn filter(name: &str) -> bool {
    matches!(
        name,
        "cat" | "sed" | "awk" | "tr" | "tee" | "grep" | "cut" | "head" | "tail" | "base64" | "gzip"
    )
}

fn producer(name: &str, args: &[&str]) -> bool {
    if name == "curl" {
        // An explicit file download does not feed the pipeline.
        return args.iter().any(|arg| web_url(unquote(arg)))
            && !args.iter().any(|arg| {
                let arg = unquote(arg);
                matches!(arg, "-O" | "--remote-name" | "--remote-name-all")
                    || (arg.starts_with("--output=") && arg != "--output=-")
            })
            && !args.windows(2).any(|pair| {
                matches!(unquote(pair[0]), "-o" | "--output") && unquote(pair[1]) != "-"
            });
    }
    if name == "wget" {
        // wget normally saves to a file; only -O -/--output-document=- streams.
        return args.windows(2).any(|arg| {
            unquote(arg[1]) == "-" && matches!(unquote(arg[0]), "-O" | "--output-document")
        }) || args
            .iter()
            .any(|arg| matches!(unquote(arg), "-O-" | "--output-document=-"));
    }
    !args.is_empty() && (matches!(name, "echo" | "printf" | "git" | "find") || filter(name))
}

fn web_url(arg: &str) -> bool {
    arg.strip_prefix("https://")
        .or_else(|| arg.strip_prefix("http://"))
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
}

fn stage(words: &[&str], piped: bool, evidence: &mut Evidence) {
    let Some((name, args)) = command(words) else {
        return;
    };
    evidence.pipeline |= piped && shell(name) && shell_from_stdin(args);
    evidence.download |=
        matches!(name, "curl" | "wget") && args.iter().any(|arg| web_url(unquote(arg)));
    let first = args.first().map(|word| unquote(word)).unwrap_or("");
    let has = |flag: &str| {
        args.iter()
            .any(|word| unquote(word).eq_ignore_ascii_case(flag))
    };
    let lower = name.to_ascii_lowercase();
    let win = lower.strip_suffix(".exe").unwrap_or(&lower);
    use Category::{FileSystem, NativeCode, Network, Obfuscation, SystemCommand};
    let finding = match (name, win) {
        _ if shell(name) && args.len() > 1 && has("-c") => {
            ("a shell command invocation", SystemCommand)
        }
        (_, "cmd") if args.len() > 1 && (has("/c") || has("/k")) => {
            ("a Windows command invocation", SystemCommand)
        }
        (_, "powershell" | "pwsh") if first.starts_with('-') => {
            ("a PowerShell command invocation", SystemCommand)
        }
        (_, "invoke-expression" | "start-process" | "rundll32" | "regsvr32" | "mshta")
            if !args.is_empty() =>
        {
            ("a Windows code or process launch", SystemCommand)
        }
        (_, "invoke-webrequest") if !args.is_empty() => ("a PowerShell download", Network),
        (_, "certutil") if has("-urlcache") => ("a Windows download command", Network),
        (_, "bitsadmin") if has("/transfer") => ("a Windows download command", Network),
        (_, "schtasks") if has("/create") => ("a Windows scheduled task", SystemCommand),
        (_, "reg")
            if matches!(first.to_ascii_lowercase().as_str(), "add" | "delete")
                && args.len() > 1 =>
        {
            ("a Windows registry change", SystemCommand)
        }
        (_, "vssadmin") if first.eq_ignore_ascii_case("delete") => {
            ("a Windows backup deletion", FileSystem)
        }
        ("osascript" | "launchctl" | "systemctl" | "crontab" | "sudo", _) if !args.is_empty() => {
            ("a system command invocation", SystemCommand)
        }
        ("security", _) if first == "find-generic-password" => {
            ("a macOS keychain command", FileSystem)
        }
        ("rm", _) if args.len() > 1 && (has("-rf") || has("-fr")) => {
            ("recursive file deletion", FileSystem)
        }
        ("chmod", _) if args.len() > 1 && matches!(first, "+x" | "777") => {
            ("a file permission change", FileSystem)
        }
        ("base64", _) if has("-d") || has("--decode") => {
            ("a payload decoding command", Obfuscation)
        }
        ("nc" | "ncat", _) if args.len() > 1 && has("-e") => {
            ("a network process invocation", Network)
        }
        _ if words
            .iter()
            .take_while(|word| assignment(word))
            .any(|word| {
                word.starts_with("LD_PRELOAD=") || word.starts_with("DYLD_INSERT_LIBRARIES=")
            }) =>
        {
            ("a dynamic library override", NativeCode)
        }
        _ => return,
    };
    evidence.command.get_or_insert(finding);
}
