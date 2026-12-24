struct Known {
    flags: &'static [&'static str],
    attached: &'static [&'static str],
    valued: &'static [&'static str],
}

#[derive(Default)]
struct Call<'a> {
    options: Vec<String>,
    operands: Vec<&'a str>,
}

impl Call<'_> {
    fn count(&self, names: &[&str]) -> usize {
        self.options
            .iter()
            .filter(|o| names.contains(&o.as_str()))
            .count()
    }
}

fn read_call<'a>(args: &'a [String], known: &Known, options_first: bool) -> Option<Call<'a>> {
    let mut call = Call::default();
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        if word == "--" {
            call.operands.extend(words);
            break;
        }
        if !word.starts_with('-') || word == "-" {
            call.operands.push(word);
            if options_first {
                for word in words {
                    if word.starts_with('-') {
                        return None;
                    }
                    call.operands.push(word);
                }
                break;
            }
            continue;
        }
        if word.starts_with("--") {
            let (name, value) = match word.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (word, None),
            };
            let certain = match value {
                Some(_) => known.attached.contains(&name) || known.valued.contains(&name),
                None if known.valued.contains(&name) => plain_value(words.next()),
                None => known.flags.contains(&name) || known.attached.contains(&name),
            };
            if !certain {
                return None;
            }
            call.options.push(name.to_string());
            continue;
        }
        let cluster = &word[1..];
        for (at, c) in cluster.char_indices() {
            let name = format!("-{c}");
            let ends = at + c.len_utf8() == cluster.len();
            let name = name.as_str();
            let takes_rest = if known.valued.contains(&name) {
                if ends && !plain_value(words.next()) {
                    return None;
                }
                true
            } else if known.attached.contains(&name) {
                true
            } else if known.flags.contains(&name) {
                false
            } else {
                return None;
            };
            call.options.push(name.to_string());
            if takes_rest {
                break;
            }
        }
    }
    Some(call)
}

fn plain_value(word: Option<&str>) -> bool {
    word.is_some_and(|w| !w.starts_with('-'))
}

const CONFIG: Known = Known {
    flags: &[
        "--get",
        "--get-all",
        "--get-regexp",
        "--get-urlmatch",
        "--list",
        "-l",
        "--global",
        "--system",
        "--local",
        "--worktree",
        "--null",
        "-z",
        "--name-only",
        "--includes",
        "--no-includes",
        "--show-origin",
        "--show-scope",
        "--bool",
        "--int",
        "--bool-or-int",
        "--path",
        "--fixed-value",
    ],
    attached: &[],
    valued: &["--type", "--default"],
};

pub(crate) fn config_reads(args: &[String]) -> bool {
    let Some(call) = read_call(args, &CONFIG, true) else {
        return false;
    };
    let lists = call.count(&["--list", "-l"]);
    let gets = call.count(&["--get", "--get-all", "--get-regexp"]);
    let matches = call.count(&["--get-urlmatch"]);
    match (lists, gets, matches) {
        (1, 0, 0) => call.operands.is_empty(),
        (0, 1, 0) => matches!(call.operands.len(), 1 | 2),
        (0, 0, 1) => call.operands.len() == 2,
        _ => false,
    }
}
