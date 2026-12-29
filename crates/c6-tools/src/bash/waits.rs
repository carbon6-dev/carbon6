//! Recognize deliberate waits at command positions, not mentions in arguments.
//! This is a scheduling heuristic, not an interpreter or security boundary.
fn seconds(word: &str) -> Option<f64> {
    let (number, scale) = match word.as_bytes().last()? {
        b's' => (&word[..word.len() - 1], 1.),
        b'm' => (&word[..word.len() - 1], 60.),
        b'h' => (&word[..word.len() - 1], 3600.),
        b'd' => (&word[..word.len() - 1], 86400.),
        _ => (word, 1.),
    };
    let value = number.parse::<f64>().ok()? * scale;
    (value.is_finite() && value >= 0.).then_some(value)
}

pub(super) fn refuse(script: &str, limit: u64) -> bool {
    let mut chars = script.chars().peekable();
    let mut quote = None;
    let mut word = String::new();
    let mut words = Vec::new();
    let mut loops = 0usize;
    let mut total = 0.;
    loop {
        let next = chars.next();
        let ch = next.unwrap_or(';');
        if next.is_some() {
            if ch == '\\' && quote != Some('\'') {
                if let Some(c) = chars.next()
                    && c != '\n'
                {
                    word.push(c);
                }
                continue;
            }
            if let Some(q) = quote {
                if q == ch {
                    quote = None;
                } else {
                    word.push(ch);
                }
                continue;
            }
            if matches!(ch, '\'' | '"') {
                quote = Some(ch);
                continue;
            }
            if ch == '#' && word.is_empty() {
                while chars.next_if(|c| *c != '\n').is_some() {}
                continue;
            }
        }
        let boundary = ";|&()\n".contains(ch);
        if !boundary && !ch.is_whitespace() {
            word.push(ch);
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if !boundary {
            continue;
        }
        let mut args = words.drain(..);
        while let Some(cmd) = args.next() {
            match cmd.rsplit('/').next().unwrap() {
                "while" | "until" | "for" => {
                    loops += 1;
                    continue;
                }
                "done" => loops = loops.saturating_sub(1),
                "do" | "then" | "else" | "if" | "{" | "!" | "exec" | "command" | "env" | "time" => continue,
                "watch" => return true,
                "sleep" | "timeout" | "gtimeout" => {
                    if loops != 0 {
                        return true;
                    }
                    let sleep = cmd.ends_with("sleep");
                    let mut found = false;
                    while let Some(arg) = args.next() {
                        if matches!(arg.as_str(), "-k" | "-s" | "--kill-after" | "--signal") && !sleep {
                            args.next();
                            continue;
                        }
                        if arg.starts_with('-') {
                            continue;
                        }
                        if found && (arg.contains('>') || arg.contains('<')) {
                            break;
                        }
                        let Some(n) = seconds(&arg) else { return true };
                        if !sleep && n == 0. {
                            return true;
                        }
                        total += n;
                        found = true;
                        if !sleep {
                            break;
                        }
                    }
                    if !found || total > limit as f64 {
                        return true;
                    }
                }
                s if s.contains('=') => continue,
                _ => (),
            }
            break;
        }
        if next.is_none() {
            return false;
        }
    }
}

#[test]
fn cumulative_and_indeterminate_waits() {
    for s in [
        "sleep 60",
        "sleep 10; sleep 20.1",
        "sleep 1 30",
        "timeout -k 1 2m cmd",
        "watch date",
        "sleep $n",
        "until ok; do sleep 1; done",
        "while sleep 1; do :; done",
        "sleep 5 && /bin/sleep 26",
    ] {
        assert!(refuse(s, 30), "{s}");
    }
    for s in [
        "sleep .5m",
        "timeout 20s cmd && sleep 10",
        "echo 'foo; sleep 70'",
        "# sleep 60\necho sleep 100",
        "while read x; do echo $x; done; sleep 1",
    ] {
        assert!(!refuse(s, 30), "{s}");
    }
}
