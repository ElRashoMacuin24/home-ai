use crate::project_files::SourceQuery;
use std::path::PathBuf;

pub(crate) const MAX_EDIT_TARGETS: usize = 4;
pub(crate) const MAX_PROJECT_FILE_INDEX: usize = 128;
pub(crate) const PROJECT_FILE_PAGE_SIZE: usize = 8;

const EDIT_PREFIXES: &[&str] = &[
    "change project files",
    "change project file",
    "change files",
    "change file",
    "edit project files",
    "edit project file",
    "edit files",
    "edit file",
    "start a swarm edit in",
    "start a swarm at it in",
];
const FILE_LIST_PREFIXES: &[&str] = &["project files", "list project files", "show project files"];
const SEARCH_PREFIXES: &[&str] = &[
    "search project for",
    "search the project for",
    "find in project",
];
const READY_PR_PREFIXES: &[&str] = &[
    "mark pull request",
    "mark the pull request",
    "mark draft pull request",
    "mark pr",
];
const MERGE_PR_PREFIXES: &[&str] = &["merge pull request", "merge the pull request", "merge pr"];
const REPAIR_CI_PREFIXES: &[&str] = &[
    "repair ci for pull request",
    "repair c i for pull request",
    "fix checks for pull request",
    // The voice frontend transcribed both homophones in this command.
    "fix cheques for poll request",
    "fix checks for poll request",
    "fix cheques for pull request",
];
const RERUN_CI_PREFIXES: &[&str] = &[
    "rerun ci for pull request",
    "rerun c i for pull request",
    "rerun checks for pull request",
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EditTarget {
    Path(String),
    Catalog(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Status,
    Trust {
        name: String,
        path: PathBuf,
    },
    Use(String),
    Forget(String),
    Lock,
    Folders,
    ProjectFiles(usize),
    SearchProject(SourceQuery),
    Read(PathBuf),
    SaveSwarmReport(PathBuf),
    EditProject {
        targets: Vec<EditTarget>,
        goal: String,
    },
    RunProjectTests,
    RunCargoTests,
    UndoProjectEdit,
    PublishSwarmChanges,
    ReadyPullRequest(u64),
    MergePullRequest(u64),
    RepairPullRequestCi(u64),
    RerunPullRequestCi(u64),
    Approve(String),
    Deny(Option<String>),
}

impl Command {
    pub(crate) fn is_project_work(&self) -> bool {
        matches!(
            self,
            Self::EditProject { .. }
                | Self::RunProjectTests
                | Self::RunCargoTests
                | Self::PublishSwarmChanges
                | Self::ReadyPullRequest(_)
                | Self::MergePullRequest(_)
                | Self::RepairPullRequestCi(_)
                | Self::RerunPullRequestCi(_)
        )
    }
}

/// Recognize explicit permission controls in a typed or transcribed turn.
pub(crate) fn recognize(text: &str) -> Option<Command> {
    let text = text.trim();
    if text.chars().any(char::is_control) {
        return None;
    }
    let control = without_sentence_end(text);
    if let Some((verb, code)) = confirmation_request(control) {
        return match verb {
            "approve" => approval_code(code).map(Command::Approve),
            _ if code.is_empty() => Some(Command::Deny(None)),
            _ => approval_code(code).map(|code| Command::Deny(Some(code))),
        };
    }
    let simple = match control.to_ascii_lowercase().as_str() {
        "permissions status" | "show permissions" => Some(Command::Status),
        "project folders" => Some(Command::Folders),
        "run project tests" | "run the project tests" => Some(Command::RunProjectTests),
        "run cargo tests" | "run cargo test" | "run the cargo tests" | "run the cargo test" => {
            Some(Command::RunCargoTests)
        }
        "undo last project edit" | "undo the last project edit" => Some(Command::UndoProjectEdit),
        "publish swarm changes" | "publish the swarm changes" | "open a draft pull request" => {
            Some(Command::PublishSwarmChanges)
        }
        // Zipformer varied both the first and last word in the live fixture.
        "lock permissions"
        | "lock project access"
        | "lock project acces"
        | "locke project access"
        | "locke project acces" => Some(Command::Lock),
        _ => None,
    };
    if simple.is_some() {
        return simple;
    }
    let pr_control = tail(control, "please").unwrap_or(control);
    if let Some(body) = READY_PR_PREFIXES
        .iter()
        .find_map(|prefix| tail(pr_control, prefix))
    {
        let (number, action) = body.rsplit_once(char::is_whitespace)?;
        if action.eq_ignore_ascii_case("ready") {
            return pull_request_number(number.trim_end()).map(Command::ReadyPullRequest);
        }
        return None;
    }
    if let Some(number) = MERGE_PR_PREFIXES
        .iter()
        .find_map(|prefix| tail(pr_control, prefix))
    {
        return pull_request_number(number).map(Command::MergePullRequest);
    }
    if let Some(number) = REPAIR_CI_PREFIXES
        .iter()
        .find_map(|prefix| tail(pr_control, prefix))
    {
        return pull_request_number(number).map(Command::RepairPullRequestCi);
    }
    if let Some(number) = RERUN_CI_PREFIXES
        .iter()
        .find_map(|prefix| tail(pr_control, prefix))
    {
        return pull_request_number(number).map(Command::RerunPullRequestCi);
    }
    for prefix in FILE_LIST_PREFIXES {
        if control.eq_ignore_ascii_case(prefix) {
            return Some(Command::ProjectFiles(1));
        }
        if let Some(page) = tail(control, prefix).and_then(|text| tail(text, "page")) {
            let page = catalog_number(page)?;
            let pages = MAX_PROJECT_FILE_INDEX.div_ceil(PROJECT_FILE_PAGE_SIZE);
            return (1..=pages)
                .contains(&page)
                .then_some(Command::ProjectFiles(page));
        }
    }
    if let Some(query) = SEARCH_PREFIXES.iter().find_map(|prefix| tail(text, prefix)) {
        let (query, quoted) = argument(query)?;
        let query = if quoted {
            query
        } else {
            without_sentence_end(query)
        };
        return SourceQuery::new(query).map(Command::SearchProject);
    }

    if let Some(body) = tail(text, "trust project") {
        let (name, path) = trust_parts(body)?;
        return Some(Command::Trust {
            name: project_name(name)?,
            path: absolute_folder(path)?,
        });
    }
    if let Some(name) = tail(control, "use project") {
        return Some(Command::Use(project_name(name)?));
    }
    if let Some(name) = tail(control, "forget project") {
        return Some(Command::Forget(project_name(name)?));
    }
    if let Some(path) = tail(text, "read project file") {
        let (name, literal) = argument(path)?;
        let path = if literal {
            name.to_owned()
        } else if let Some(spelling) = tail(name, "spell") {
            spell_path(spelling)?
        } else {
            spoken_source_path(name)?
        };
        return project_path(path).map(|path| Command::Read(PathBuf::from(path)));
    }
    if let Some(path) = tail(text, "save the swarm report as") {
        return Some(Command::SaveSwarmReport(relative_file(path)?));
    }
    if let Some(body) = EDIT_PREFIXES.iter().find_map(|prefix| tail(text, prefix)) {
        return edit_project(body, false);
    }
    // A live recognizer can render "edit" as "added". Recover only the
    // explicit numbered workflow, where the chosen paths are already on screen.
    if let Some(body) = tail(text, "added project files").or_else(|| tail(text, "added files")) {
        return edit_project(body, true);
    }
    None
}

/// Identify explicit command families so malformed controls get syntax help.
pub(crate) fn reserved(text: &str) -> bool {
    let text = without_sentence_end(text.trim());
    if confirmation_request(text).is_some() {
        return true;
    }
    let pr_control = tail(text, "please").unwrap_or(text);
    if READY_PR_PREFIXES
        .iter()
        .chain(MERGE_PR_PREFIXES)
        .chain(REPAIR_CI_PREFIXES)
        .chain(RERUN_CI_PREFIXES)
        .any(|family| pr_control.eq_ignore_ascii_case(family) || tail(pr_control, family).is_some())
    {
        return true;
    }
    [
        "permissions status",
        "show permissions",
        "project folders",
        "lock project",
        "locke project",
        "lock permissions",
        "trust project",
        "use project",
        "forget project",
        "read project file",
        "save the swarm report as",
        "added project files",
        "added files",
        "run project tests",
        "run the project tests",
        "run cargo test",
        "run cargo tests",
        "run the cargo test",
        "undo last project edit",
        "undo the last project edit",
        "run the cargo tests",
        "publish swarm changes",
        "publish the swarm changes",
        "open a draft pull request",
    ]
    .into_iter()
    .chain(EDIT_PREFIXES.iter().copied())
    .chain(FILE_LIST_PREFIXES.iter().copied())
    .chain(SEARCH_PREFIXES.iter().copied())
    .any(|family| text.eq_ignore_ascii_case(family) || tail(text, family).is_some())
}

fn pull_request_number(text: &str) -> Option<u64> {
    let number = tail(text, "number").unwrap_or(text);
    let number = number.strip_prefix('#').unwrap_or(number).trim();
    let number = catalog_number(if number.eq_ignore_ascii_case("won") {
        "one"
    } else {
        number
    })? as u64;
    (1..=i32::MAX as u64).contains(&number).then_some(number)
}

/// Find sensitive confirmation text before wake stripping or final recognition.
pub(crate) fn contains_confirmation(text: &str) -> bool {
    let mut after_decision = false;
    let mut after_the = false;
    let mut after_clipped_request = false;
    let lower = text.to_ascii_lowercase();
    for (index, word) in lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .enumerate()
    {
        if after_clipped_request && starts_code(word) {
            return true;
        }
        if (after_decision && ("request".starts_with(word) || starts_code(word)))
            || (after_the && "request".starts_with(word))
        {
            return true;
        }
        if matches!(word, "approverequest" | "denyrequest") {
            return true;
        }
        after_the = after_decision && word == "the";
        after_decision = word == "deny" || (word.len() >= 4 && "approve".starts_with(word));
        // Speech can begin after the decision verb. Redact the partial code
        // in that case while leaving the command unrecognized.
        after_clipped_request = index == 0 && word == "request";
    }
    false
}

fn starts_code(word: &str) -> bool {
    word.as_bytes().first().is_some_and(u8::is_ascii_digit)
        || approval_digit(word).is_some()
        || spoken_teen(word).is_some()
        || spoken_tens(word).is_some()
        || [
            "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
            "double", "triple",
        ]
        .iter()
        .any(|number| number.starts_with(word))
}

fn confirmation_request(text: &str) -> Option<(&'static str, &str)> {
    let text = confirmation_tail(text, "please")
        .or_else(|| confirmation_tail(text, "i"))
        .unwrap_or(text);
    let (verb, rest) = ["approve", "deny"]
        .into_iter()
        .find_map(|verb| confirmation_tail(text, verb).map(|rest| (verb, rest)))?;
    let rest = confirmation_tail(rest, "the").unwrap_or(rest);
    let code = confirmation_tail(rest, "request")?;
    if let Some(end) = code.len().checked_sub("please".len()) {
        if code
            .get(end..)
            .is_some_and(|word| word.eq_ignore_ascii_case("please"))
        {
            let body = &code[..end];
            if body.is_empty() || body.ends_with(confirmation_separator) {
                return Some((verb, body.trim_end_matches(confirmation_separator)));
            }
        }
    }
    Some((verb, code))
}

fn confirmation_separator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ',' | ':')
}

fn confirmation_tail<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.get(word.len()..)?;
    (text[..word.len()].eq_ignore_ascii_case(word)
        && (rest.is_empty() || rest.starts_with(confirmation_separator)))
    .then(|| rest.trim_start_matches(confirmation_separator))
}

fn tail<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = text.get(prefix.len()..)?;
    if !text.get(..prefix.len())?.eq_ignore_ascii_case(prefix)
        || !rest.starts_with(char::is_whitespace)
    {
        return None;
    }
    Some(rest.trim())
}

fn without_sentence_end(text: &str) -> &str {
    text.trim_end_matches(['.', '?', '!']).trim_end()
}

fn approval_code(text: &str) -> Option<String> {
    if text.len() > 96 {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let mut digits = String::with_capacity(4);
    for group in lower.split(',').map(str::trim) {
        if group.is_empty()
            || group.starts_with('-')
            || group.ends_with('-')
            || group.contains("--")
        {
            return None;
        }
        let mut words = group
            .split(|ch: char| ch.is_whitespace() || ch == '-')
            .filter(|word| !word.is_empty())
            .peekable();
        while let Some(word) = words.next() {
            if word.bytes().all(|byte| byte.is_ascii_digit()) {
                if digits.len() + word.len() > 4 {
                    return None;
                }
                digits.push_str(word);
            } else if let Some(digit) = approval_digit(word) {
                digits.push(digit);
            } else if let Some(teen) = spoken_teen(word) {
                digits.push_str(&teen.to_string());
            } else if let Some(tens) = spoken_tens(word) {
                // Read the ordinary English number greedily. A comma marks
                // an explicit group boundary, so twenty-one is never guessed
                // as two zero followed by one.
                let ones = words
                    .peek()
                    .and_then(|word| approval_digit(word))
                    .and_then(|digit| digit.to_digit(10))
                    .filter(|&digit| digit > 0);
                if ones.is_some() {
                    words.next();
                }
                digits.push_str(&(tens + ones.unwrap_or(0) as usize).to_string());
            } else {
                let count = match word {
                    "double" => 2,
                    "triple" => 3,
                    _ => return None,
                };
                let digit = approval_digit(words.next()?)?;
                digits.extend(std::iter::repeat_n(digit, count));
            }
            if digits.len() > 4 {
                return None;
            }
        }
    }
    (digits.len() == 4).then_some(digits)
}

fn approval_digit(word: &str) -> Option<char> {
    match word {
        "o" => Some('0'),
        "won" => Some('1'),
        "to" | "too" => Some('2'),
        "tree" => Some('3'),
        "for" => Some('4'),
        "ate" => Some('8'),
        "niner" => Some('9'),
        _ => spoken_digit(word),
    }
}

fn spoken_digit(word: &str) -> Option<char> {
    Some(match word {
        "0" | "zero" | "oh" => '0',
        "1" | "one" => '1',
        "2" | "two" => '2',
        "3" | "three" => '3',
        "4" | "four" => '4',
        "5" | "five" => '5',
        "6" | "six" => '6',
        "7" | "seven" => '7',
        "8" | "eight" => '8',
        "9" | "nine" => '9',
        _ => return None,
    })
}

fn edit_project(mut input: &str, only_numbered: bool) -> Option<Command> {
    let mut targets = Vec::new();
    while targets.len() < MAX_EDIT_TARGETS {
        let literal = opening_quote(input).is_some();
        let (name, rest) = if literal {
            quoted(input)?
        } else {
            let lower = input.to_ascii_lowercase();
            let split = [lower.find(" and "), lower.find(" to "), input.find(',')]
                .into_iter()
                .flatten()
                .min()?;
            (input[..split].trim(), &input[split..])
        };
        let target = edit_target(name, literal)?;
        if (only_numbered
            && (!matches!(target, EditTarget::Catalog(_)) || tail(name, "file").is_none()))
            || targets
                .iter()
                .any(|existing| same_target(existing, &target))
        {
            return None;
        }
        targets.push(target);
        let rest = rest.trim_start();
        if let Some(goal) = tail(rest, "to") {
            if goal.is_empty() || (only_numbered && targets.len() < 2) {
                return None;
            }
            return Some(Command::EditProject {
                targets,
                goal: goal.to_owned(),
            });
        }
        input = if let Some(rest) = rest.strip_prefix(',') {
            let rest = rest.trim_start();
            tail(rest, "and").unwrap_or(rest)
        } else {
            let next = tail(rest, "and")?;
            let number = tail(name, "file").unwrap_or(name);
            if !literal
                && number.eq_ignore_ascii_case("one hundred")
                && tail(next, "file").is_none()
            {
                // "One hundred and twenty" can refer to one number or two
                // catalog entries. A repeated "file" disambiguates a list.
                return None;
            }
            next
        };
    }
    None
}

fn edit_target(name: &str, literal: bool) -> Option<EditTarget> {
    if !literal {
        let number_text = tail(name, "file").unwrap_or(name);
        if let Some(index) = catalog_number(number_text) {
            return (1..=MAX_PROJECT_FILE_INDEX)
                .contains(&index)
                .then_some(EditTarget::Catalog(index));
        }
        if let Some(spelling) = tail(name, "spell") {
            return project_path(spell_path(spelling)?).map(EditTarget::Path);
        }
    }
    let path = if literal {
        name.to_owned()
    } else {
        let words = name.split_whitespace().count();
        // A recognizer may drop the separator in a filename such as CALC DOT
        // PYTHON. Always require an explicit separator or a quoted path here.
        if words > 1
            && !name
                .split_whitespace()
                .any(|word| path_symbol(word).is_some())
        {
            return None;
        }
        spoken_source_path(name)?
    };
    project_path(path).map(EditTarget::Path)
}

fn same_target(left: &EditTarget, right: &EditTarget) -> bool {
    match (left, right) {
        (EditTarget::Path(left), EditTarget::Path(right)) => left
            .replace('\\', "/")
            .eq_ignore_ascii_case(&right.replace('\\', "/")),
        _ => left == right,
    }
}

fn project_path(path: String) -> Option<String> {
    (path.len() <= 1024
        && path
            .split(['\\', '/'])
            .all(|component| !matches!(component, "." | "..") && file_component(component)))
    .then_some(path)
}

fn spoken_source_path(name: &str) -> Option<String> {
    let path = path_argument(name)?;
    if name.to_ascii_lowercase().contains(" dot ") {
        if let Some((stem, extension)) = path.rsplit_once('.') {
            let extension = match extension.to_ascii_lowercase().as_str() {
                "r s" | "rust" => "rs",
                "p y" | "pie" | "pi" | "python" => "py",
                "t o m l" => "toml",
                "m d" => "md",
                "t x t" => "txt",
                "j s o n" => "json",
                _ => extension,
            };
            return Some(format!("{stem}.{extension}"));
        }
    }
    Some(path)
}

fn spell_path(text: &str) -> Option<String> {
    const LETTERS: [&str; 26] = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliet", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra",
        "tango", "uniform", "victor", "whiskey", "xray", "yankee", "zulu",
    ];
    let mut path = String::new();
    for word in text.split_whitespace() {
        let word = word.to_ascii_lowercase();
        let character = match word.as_str() {
            "slash" | "backslash" => '/',
            "dot" => '.',
            "dash" | "hyphen" => '-',
            "underscore" => '_',
            "space" => ' ',
            word if word.len() == 1 && word.as_bytes()[0].is_ascii_alphanumeric() => {
                char::from(word.as_bytes()[0])
            }
            word => match spoken_digit(word) {
                Some(digit) => digit,
                None => {
                    let letter = LETTERS.iter().position(|code| code == &word)?;
                    char::from(b'a' + letter as u8)
                }
            },
        };
        path.push(character);
    }
    Some(path)
}

fn catalog_number(text: &str) -> Option<usize> {
    let input = text.to_ascii_lowercase();
    let mut digits = String::new();
    for word in input.split_whitespace() {
        if word.bytes().all(|byte| byte.is_ascii_digit()) {
            digits.push_str(word);
        } else if let Some(digit) = spoken_digit(word) {
            digits.push(digit);
        } else {
            digits.clear();
            break;
        }
    }
    if !digits.is_empty() {
        return digits.parse().ok();
    }
    if input == "one hundred" {
        return Some(100);
    }
    if let Some(rest) = input.strip_prefix("one hundred ") {
        let remainder = catalog_number(rest)?;
        return (remainder < 100).then_some(100 + remainder);
    }
    if let Some(teen) = spoken_teen(&input) {
        return Some(teen);
    }
    let (tens, ones) = input.split_once([' ', '-']).unwrap_or((&input, ""));
    let tens = spoken_tens(tens)?;
    let ones = if ones.is_empty() {
        0
    } else {
        spoken_digit(ones)?.to_digit(10)? as usize
    };
    Some(tens + ones)
}

fn spoken_teen(word: &str) -> Option<usize> {
    const TEENS: [&str; 10] = [
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
        "nineteen",
    ];
    TEENS
        .iter()
        .position(|&number| number == word)
        .map(|index| 10 + index)
}

fn spoken_tens(word: &str) -> Option<usize> {
    Some(match word {
        "twenty" => 20,
        "thirty" => 30,
        "forty" => 40,
        "fifty" => 50,
        "sixty" => 60,
        "seventy" => 70,
        "eighty" => 80,
        "ninety" => 90,
        _ => return None,
    })
}

fn trust_parts(body: &str) -> Option<(&str, &str)> {
    if opening_quote(body).is_some() {
        let (name, rest) = quoted(body)?;
        return Some((name, tail(rest.trim_start(), "at")?));
    }
    let split = body.to_ascii_lowercase().find(" at ")?;
    Some((body[..split].trim(), body[split + 4..].trim()))
}

fn opening_quote(text: &str) -> Option<(char, char)> {
    let opening = text.chars().next()?;
    let closing = match opening {
        '"' | '\'' => opening,
        '“' => '”',
        '‘' => '’',
        _ => return None,
    };
    Some((opening, closing))
}

fn quoted(text: &str) -> Option<(&str, &str)> {
    let (opening, closing) = opening_quote(text)?;
    text[opening.len_utf8()..].split_once(closing)
}

fn argument(text: &str) -> Option<(&str, bool)> {
    if opening_quote(text).is_none() {
        return Some((text, false));
    }
    let (inner, remainder) = quoted(text)?;
    without_sentence_end(remainder.trim())
        .is_empty()
        .then_some((inner, true))
}

fn project_name(text: &str) -> Option<String> {
    let (name, _) = argument(text)?;
    (name.len() <= 48
        && name.trim() == name
        && !name.contains("  ")
        && name.bytes().any(|byte| byte.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'-')))
    .then(|| name.to_owned())
}

fn path_argument(text: &str) -> Option<String> {
    let (text, literal) = argument(text)?;
    if text.is_empty() || text.len() > 1024 {
        return None;
    }
    let spoken = without_sentence_end(text);
    if literal
        || spoken.contains([':', '\\', '/', '.'])
        || !spoken
            .split_whitespace()
            .any(|word| path_symbol(word).is_some())
    {
        return Some(text.to_owned());
    }

    let mut path = String::with_capacity(spoken.len());
    let mut follows_word = false;
    let mut words = spoken.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let mut symbol = path_symbol(word);
        if words
            .peek()
            .is_some_and(|next| next.eq_ignore_ascii_case("slash"))
        {
            if word.eq_ignore_ascii_case("back") {
                symbol = Some('\\');
                words.next();
            } else if word.eq_ignore_ascii_case("forward") {
                symbol = Some('/');
                words.next();
            }
        }
        if let Some(symbol) = symbol {
            path.push(symbol);
            follows_word = false;
        } else {
            if follows_word {
                path.push(' ');
            }
            path.push_str(word);
            follows_word = true;
        }
    }
    Some(path)
}

fn path_symbol(word: &str) -> Option<char> {
    if word.eq_ignore_ascii_case("colon") {
        Some(':')
    } else if word.eq_ignore_ascii_case("backslash") {
        Some('\\')
    } else if word.eq_ignore_ascii_case("slash") {
        Some('/')
    } else if word.eq_ignore_ascii_case("dot") {
        Some('.')
    } else {
        None
    }
}

fn absolute_folder(text: &str) -> Option<PathBuf> {
    let path = spoken_drive_path(text).or_else(|| path_argument(text))?;
    let bytes = path.as_bytes();
    let rest = match bytes {
        [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic() => &path[3..],
        [b'/', ..] if cfg!(unix) => &path[1..],
        _ => return None,
    };
    let rest = rest.trim_end_matches(['\\', '/']);
    (rest.is_empty() || rest.split(['\\', '/']).all(file_component)).then(|| PathBuf::from(path))
}

fn spoken_drive_path(text: &str) -> Option<String> {
    let (drive, rest) = text.split_once(char::is_whitespace)?;
    let drive = match drive.to_ascii_lowercase().as_str() {
        "see" | "sea" => 'C',
        _ if drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic() => {
            char::from(drive.as_bytes()[0]).to_ascii_uppercase()
        }
        _ => return None,
    };
    let rest = rest.trim_start();
    let body = ["drive", "colon", "colin", "cole and"]
        .into_iter()
        .find_map(|separator| tail(rest, separator))?;
    let path = path_argument(body)?;
    path.starts_with(['\\', '/'])
        .then(|| format!("{drive}:{path}"))
}

fn relative_file(text: &str) -> Option<PathBuf> {
    let path = path_argument(text)?;
    (!path.contains(['\\', '/']) && file_component(&path)).then(|| PathBuf::from(path))
}

fn file_component(name: &str) -> bool {
    if name.is_empty()
        || name.ends_with(['.', ' '])
        || name.contains(['<', '>', ':', '"', '|', '?', '*'])
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return false;
    }
    let device_number = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    !device_number.is_some_and(|number| {
        matches!(
            number,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pull_request_ready_and_merge_are_distinct_explicit_commands() {
        for (phrase, kind) in [
            ("Mark pull request one ready.", Command::ReadyPullRequest(1)),
            (
                "Please mark draft pull request number twenty-seven ready",
                Command::ReadyPullRequest(27),
            ),
            ("Merge the pull request #42", Command::MergePullRequest(42)),
            ("Merge pull request won.", Command::MergePullRequest(1)),
        ] {
            let command = recognize(phrase).expect(phrase);
            assert_eq!(command, kind);
            assert!(command.is_project_work());
            assert!(reserved(phrase));
        }
        for phrase in [
            "Merge pull request",
            "Merge PR 0",
            "Mark PR 1 ready and merge it",
            "Merge PR 1 into main",
        ] {
            assert!(reserved(phrase), "{phrase}");
            assert!(recognize(phrase).is_none(), "{phrase}");
        }
    }

    #[test]
    fn ci_repair_and_restart_require_a_specific_pull_request() {
        for (phrase, expected) in [
            (
                "Fix checks for pull request two.",
                Command::RepairPullRequestCi(2),
            ),
            (
                "Please repair C I for pull request number one",
                Command::RepairPullRequestCi(1),
            ),
            (
                "PLEASE FIX CHEQUES FOR POLL REQUEST NUMBER TWO",
                Command::RepairPullRequestCi(2),
            ),
            (
                "Rerun checks for pull request #2",
                Command::RerunPullRequestCi(2),
            ),
        ] {
            let command = recognize(phrase).expect(phrase);
            assert!(command.is_project_work());
            assert_eq!(command, expected);
        }
        for phrase in [
            "Repair CI for pull request",
            "Rerun CI for pull request 0",
            "Rerun checks for pull request two and merge",
        ] {
            assert!(reserved(phrase));
            assert!(recognize(phrase).is_none());
        }
    }

    #[test]
    fn recognizes_project_controls_with_full_names() {
        assert_eq!(recognize("Permissions status"), Some(Command::Status));
        assert_eq!(recognize("SHOW PERMISSIONS?"), Some(Command::Status));
        assert_eq!(recognize("Project folders."), Some(Command::Folders));
        assert_eq!(recognize("Lock project access."), Some(Command::Lock));
        assert_eq!(recognize("LOCKE PROJECT ACCES"), Some(Command::Lock));
        assert_eq!(recognize("LOCK PROJECT ACCES"), Some(Command::Lock));
        assert_eq!(recognize("Lock permissions."), Some(Command::Lock));
        assert_eq!(
            recognize("Use project Home AI."),
            Some(Command::Use("Home AI".into()))
        );
        assert_eq!(
            recognize("Forget project 'Lab Notes'"),
            Some(Command::Forget("Lab Notes".into()))
        );
        assert_eq!(recognize("Explain how to lock project access"), None);
    }

    #[test]
    fn project_actions_keep_filename_and_goal_separate() {
        assert_eq!(
            recognize("Edit project file calc dot python to use addition"),
            Some(Command::EditProject {
                targets: vec![EditTarget::Path("calc.py".into())],
                goal: "use addition".into()
            })
        );
        assert_eq!(
            recognize("Start a swarm edit in src slash calc dot P Y to make add return a sum"),
            Some(Command::EditProject {
                targets: vec![EditTarget::Path("src/calc.py".into())],
                goal: "make add return a sum".into()
            })
        );
        assert_eq!(
            recognize(r#"Start a swarm edit in "notes/to keep.pie" to update the heading"#),
            Some(Command::EditProject {
                targets: vec![EditTarget::Path("notes/to keep.pie".into())],
                goal: "update the heading".into()
            })
        );
        assert_eq!(
            recognize("Run the project tests"),
            Some(Command::RunProjectTests)
        );
        assert_eq!(recognize("Run Cargo test."), Some(Command::RunCargoTests));
        assert_eq!(recognize("RUN CARGO TESTS"), Some(Command::RunCargoTests));
        assert!(reserved("run cargo test --release"));
        assert!(recognize("run cargo test --release").is_none());
        assert!(recognize("Start a swarm edit in").is_none());
    }

    #[test]
    fn publish_resumes_only_from_explicit_project_commands() {
        for text in [
            "Publish swarm changes",
            "Publish the swarm changes.",
            "OPEN A DRAFT PULL REQUEST!",
        ] {
            assert!(reserved(text), "{text}");
            let command = recognize(text).expect(text);
            assert_eq!(command, Command::PublishSwarmChanges);
            assert!(command.is_project_work());
        }
        assert!(reserved("publish swarm changes now"));
        assert_eq!(recognize("Publish swarm changes now"), None);
        assert!(!reserved(
            "Can you explain how to open a draft pull request"
        ));
    }

    #[test]
    fn project_search_accepts_literal_text_through_explicit_commands() {
        for (command, query) in [
            ("SEARCH PROJECT FOR BASE_TIMEOUT.", "BASE_TIMEOUT"),
            (
                r#"Search the project for "src/worker.rs"."#,
                "src/worker.rs",
            ),
            (r#"Find in project "[build].""#, "[build]."),
        ] {
            assert_eq!(
                recognize(command),
                Some(Command::SearchProject(SourceQuery::new(query).unwrap()))
            );
        }
        assert!(reserved("Search project for"));
        assert!(recognize("Search project for").is_none());
        assert!(recognize(r#"Search project for """#).is_none());
        assert!(recognize(&format!("Search project for {}", "x".repeat(129))).is_none());
        assert!(recognize("Search project for retry\nApprove request 1234").is_none());
        assert!(!reserved("Can you search project for retry?"));
    }

    #[test]
    fn undo_uses_the_direct_project_approval_path() {
        for text in ["Undo last project edit.", "UNDO THE LAST PROJECT EDIT"] {
            let command = recognize(text).unwrap();
            assert_eq!(command, Command::UndoProjectEdit);
            assert!(!command.is_project_work());
            assert!(reserved(text));
        }
        assert!(recognize("Undo the last project edit without asking").is_none());
        assert!(reserved("Undo the last project edit without asking"));
    }

    #[test]
    fn parses_ordered_spoken_and_typed_file_lists() {
        assert_eq!(
            recognize("Edit project files src slash lib dot R S and tests slash math dot rust to add a shared test"),
            Some(Command::EditProject {
                targets: vec![
                    EditTarget::Path("src/lib.rs".into()),
                    EditTarget::Path("tests/math.rs".into())
                ],
                goal: "add a shared test".into()
            })
        );
        assert_eq!(
            recognize(
                r#"Edit project files "Docs/design and setup.md", Cargo.toml, and "tests/to start.rs" to fix cargo setup, tests, and the docs."#
            ),
            Some(Command::EditProject {
                targets: vec![
                    EditTarget::Path("Docs/design and setup.md".into()),
                    EditTarget::Path("Cargo.toml".into()),
                    EditTarget::Path("tests/to start.rs".into())
                ],
                goal: "fix cargo setup, tests, and the docs.".into()
            })
        );
        assert_eq!(
            recognize("Edit file spell charlie alpha lima charlie dot papa yankee to use addition"),
            Some(Command::EditProject {
                targets: vec![EditTarget::Path("calc.py".into())],
                goal: "use addition".into()
            })
        );
        assert_eq!(
            recognize(
                "Edit file spell s r c slash l i b underscore two dot r s to include a helper"
            ),
            Some(Command::EditProject {
                targets: vec![EditTarget::Path("src/lib_2.rs".into())],
                goal: "include a helper".into()
            })
        );
        for invalid in [
            "Edit project file KALC PYTHON to use addition",
            "Edit project file ../other.rs to update it",
            r"Edit project file C:\temp\other.rs to update it",
            r#"Edit project files "src\lib.rs" and "SRC/lib.rs" to remove duplication"#,
            "Edit project files a.rs and b.rs and c.rs and d.rs and e.rs to update them",
            "Edit project files a.rs and b.rs to",
            "ADDED PROJECT FILES calc dot python and src dot rust to change them",
        ] {
            assert!(reserved(invalid), "{invalid}");
            assert_eq!(recognize(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn catalog_voice_targets_are_exact_ordinals() {
        assert_eq!(recognize("PROJECT FILES"), Some(Command::ProjectFiles(1)));
        assert_eq!(
            recognize("Show project files page two"),
            Some(Command::ProjectFiles(2))
        );
        assert_eq!(
            recognize("LIST PROJECT FILES PAGE SIXTEEN"),
            Some(Command::ProjectFiles(16))
        );
        assert_eq!(recognize("Project files page seventeen"), None);
        let expected = Some(Command::EditProject {
            targets: vec![EditTarget::Catalog(1), EditTarget::Catalog(2)],
            goal: "update the shared value".into(),
        });
        assert_eq!(
            recognize("Change files one and two to update the shared value"),
            expected
        );
        assert_eq!(
            recognize("Edit project files file one and file 2 to update the shared value"),
            expected
        );
        assert_eq!(
            recognize("ADDED PROJECT FILES FILE ONE AND FILE TWO TO update the shared value"),
            expected
        );
        assert_eq!(
            recognize("Change files twenty-four and one hundred twenty eight to add examples"),
            Some(Command::EditProject {
                targets: vec![EditTarget::Catalog(24), EditTarget::Catalog(128)],
                goal: "add examples".into()
            })
        );
        for invalid in [
            "Change files one hundred and twenty eight to change constants",
            "Change files zero and three to update them",
            "Change files one and 1 to rewrite",
            "Change file one hundred twenty nine to rewrite",
            "ADDED FILES ONE TO THE PROJECT",
            "ADDED FILES ONE AND TWO TO THE PROJECT",
        ] {
            assert_eq!(recognize(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn typed_and_spoken_trust_preserve_path_case_and_spaces() {
        let expected = Some(Command::Trust {
            name: "Home AI".into(),
            path: PathBuf::from(r"C:\Users\Casey\Documents\Home AI"),
        });
        assert_eq!(
            recognize(r#"Trust project Home AI at "C:\Users\Casey\Documents\Home AI""#),
            expected
        );
        for drive in ["C drive", "SEA COLIN", "C COLE AND"] {
            assert_eq!(
                recognize(&format!("Trust project Home AI at {drive} backslash Users backslash Casey backslash Documents backslash Home AI")),
                expected
            );
        }
        assert_eq!(recognize("Trust project Home AI at C colon backslash Users backslash Casey backslash Documents backslash Home AI."), expected);
        assert_eq!(
            recognize("TRUST PROJECT HOME at C colon back slash Users back slash Casey"),
            Some(Command::Trust {
                name: "HOME".into(),
                path: r"C:\Users\Casey".into()
            })
        );
        assert_eq!(
            recognize(r#"Trust project "Notes at Home" at "D:\Notes  at Noon""#),
            Some(Command::Trust {
                name: "Notes at Home".into(),
                path: PathBuf::from(r"D:\Notes  at Noon"),
            })
        );
        for invalid in [
            r"Trust project Lab at C:relative",
            r"Trust project Lab at \\server\share",
            r"Trust project Lab at \\?\C:\Users\Casey",
            r"Trust project Lab at C:\Users\..\Casey",
            r#"Trust project Lab at "C:\Users\Casey" --force"#,
        ] {
            assert_eq!(recognize(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn files_stay_relative_and_exact() {
        assert_eq!(
            recognize("Read project file notes dot txt."),
            Some(Command::Read("notes.txt".into()))
        );
        assert_eq!(
            recognize("Save the swarm report as report dot md"),
            Some(Command::SaveSwarmReport("report.md".into()))
        );
        assert_eq!(
            recognize(r#"Read project file "Notes V2.txt""#),
            Some(Command::Read("Notes V2.txt".into()))
        );
        assert_eq!(
            recognize(r#"Read project file "notes dot txt""#),
            Some(Command::Read("notes dot txt".into()))
        );
        assert_eq!(
            recognize(r"Read project file Research\Notes.txt"),
            Some(Command::Read(r"Research\Notes.txt".into()))
        );
        assert_eq!(
            recognize("Read project file Research slash notes dot rust"),
            Some(Command::Read("Research/notes.rs".into()))
        );
        for invalid in [
            r"Read project file C:\Temp\test.txt",
            r"Read project file ..\note.txt",
            "Read project file Research slash slash notes dot txt",
            "Read project file dot dot slash outside dot md",
            "Read project file file.txt:stream",
            "Read project file CON.txt",
            "Save the swarm report as /outside.md",
            "Save the swarm report as Research slash report dot md",
            r#"Save the swarm report as "notes.txt" then delete it"#,
        ] {
            assert_eq!(recognize(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn approvals_require_an_exact_phrase_and_four_digits() {
        assert_eq!(
            recognize("Approve request 0123"),
            Some(Command::Approve("0123".into()))
        );
        assert_eq!(
            recognize("APPROVE REQUEST ZERO ONE TWO THREE."),
            Some(Command::Approve("0123".into()))
        );
        assert_eq!(
            recognize("Approve request 0 1 2 3"),
            Some(Command::Approve("0123".into()))
        );
        assert_eq!(
            recognize("Approve request oh 12 three."),
            Some(Command::Approve("0123".into()))
        );
        assert_eq!(
            recognize("Approve request 83 73"),
            Some(Command::Approve("8373".into()))
        );
        assert_eq!(recognize("Deny request"), Some(Command::Deny(None)));
        assert_eq!(
            recognize("Deny request nine eight seven six"),
            Some(Command::Deny(Some("9876".into())))
        );
        for invalid in [
            "Yes",
            "0123",
            "Approve 0123",
            "May I approve request 0123?",
            "Approve request 123",
            "Approve request 12345",
            "Approve request 12 345",
            "Approve request １２３４",
            "Approve request 0123 and lock access",
            "Approve request 0123\nDeny request",
            "Approve request -0123",
            "Approve request ninety one two",
            "Approve request double thirteen seven",
            "PLEASE APPROVE REQUEST SIXTY EIGHTY SEVE",
            "Request 0123",
            "Request zero one two three",
            "Do not approve request 0123",
            "Deny request 12",
        ] {
            assert_eq!(recognize(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn approval_recognition_accepts_unambiguous_grouped_transcripts() {
        for (text, code) in [
            ("Approve request eighty one ninety-seven.", "8197"),
            ("Approve request five thirty three nine", "5339"),
            ("Approve request eight nine fifteen", "8915"),
            ("Approve request eighty nine fifteen", "8915"),
            ("Please approve request sixty eighty-seven.", "6087"),
            ("Approve request 89-15", "8915"),
            ("Approve request twelve thirty four", "1234"),
            ("Please, approve the request: 89-15, please!", "8915"),
            ("I approve request WON TOO TREE FOR", "1234"),
            ("Approve request nine double five one", "9551"),
        ] {
            assert!(reserved(text), "{text}");
            assert_eq!(
                recognize(text),
                Some(Command::Approve(code.into())),
                "{text}"
            );
        }
    }

    #[test]
    fn syntax_help_requires_an_anchored_family_and_confirmation_privacy_covers_wake_text() {
        assert!(reserved("Approve request 123"));
        assert!(reserved("Read project file."));
        assert!(reserved("Show permissions!"));
        assert!(!reserved("Hello Home, approve request 1234"));
        assert!(!reserved("Can you show permissions"));
        assert!(!reserved("Approval request 1234"));
        assert!(!reserved("Project foldersize"));
        for sensitive in [
            "Hello Home, APPROVE REQUEST ZERO ONE TWO THREE",
            "My custom wake phrase deny req",
            "Approve 0123",
            "Approve zero",
            "Hello Home, approverequest four",
            "Please approve the request: seventy",
            "REQUEST FIVE THREE THREE NINE",
            "APPRO REQUEST FIVE THREE THREE NINE",
            "Request eighty",
            "Request 891",
        ] {
            assert!(contains_confirmation(sensitive), "{sensitive}");
        }
        assert!(!contains_confirmation("Request help with this project"));
        assert!(!contains_confirmation("Do you approve of this draft?"));
        assert!(!contains_confirmation("Do you approve the draft?"));
        assert!(!contains_confirmation("Do you deny the claim?"));
    }
}
