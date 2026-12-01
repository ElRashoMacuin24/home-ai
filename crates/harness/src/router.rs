use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    Direct,
    Tools,
    Deep,
}

impl Route {
    pub fn holding_phrase(self) -> Option<&'static str> {
        match self {
            Self::Direct => None,
            Self::Tools => Some("I'll check that."),
            Self::Deep => Some("Let me think that through."),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReadOnly {
    pub(crate) calculate: bool,
    pub(crate) local_time: bool,
}

impl ReadOnly {
    pub(crate) fn any(self) -> bool {
        self.calculate || self.local_time
    }
}

/// Route an utterance with bounded text matching before sending any inference request.
pub fn route(transcript: &str) -> Route {
    let text = transcript.to_ascii_lowercase();
    if deep(&text) {
        Route::Deep
    } else if read_only(&text).any()
        || (text.contains("timer") || text.contains("remind me"))
            && clauses(transcript).any(|clause| schedule_kind(clause).is_some())
    {
        Route::Tools
    } else {
        Route::Direct
    }
}

pub(crate) fn read_only(text: &str) -> ReadOnly {
    let commands = || text.split(" and ").map(command_start);
    let interrogative = commands().any(|command| {
        ["what is ", "what's ", "how much is ", "how many is "]
            .iter()
            .any(|prefix| command.starts_with(prefix))
    });
    let spoken_operator = [
        " plus ",
        " minus ",
        " times ",
        " multiplied by ",
        " divided by ",
    ]
    .iter()
    .any(|part| text.contains(part));
    let numeric_operator = interrogative
        && text
            .match_indices(['+', '-', '*', '/', '%'])
            .any(|(index, operator)| {
                text[..index]
                    .trim_end()
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_digit)
                    && text[index + operator.len()..]
                        .trim_start()
                        .as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_digit)
            });
    ReadOnly {
        calculate: commands().any(|command| {
            [
                "calculate ",
                "compute ",
                "multiply ",
                "divide ",
                "add ",
                "subtract ",
            ]
            .iter()
            .any(|prefix| command.starts_with(prefix))
        }) || interrogative && (spoken_operator || numeric_operator),
        local_time: [
            "what time is it",
            "what's the time",
            "what is the time",
            "tell me the time",
            "what time it is",
            "the current time",
            "the local time",
            "what is today's date",
            "what's today's date",
            "what day is it",
        ]
        .iter()
        .any(|part| text.contains(part)),
    }
}

fn deep(text: &str) -> bool {
    let first = command_start(text);
    [
        "analyze ",
        "analyse ",
        "compare ",
        "design ",
        "debug ",
        "evaluate ",
        "plan ",
        "troubleshoot ",
    ]
    .iter()
    .any(|prefix| first.starts_with(prefix))
        || [
            "step by step",
            "trade-offs",
            "tradeoffs",
            "trade offs",
            "pros and cons",
            "help me plan",
            "make a plan",
            "come up with a plan",
            "which option",
            "in depth",
        ]
        .iter()
        .any(|part| text.contains(part))
}

pub(crate) fn command_start(mut text: &str) -> &str {
    text = text.trim_start();
    for _ in 0..3 {
        let Some(rest) = [
            "please ",
            "can you ",
            "could you ",
            "would you ",
            "okay ",
            "ok ",
        ]
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix)) else {
            break;
        };
        text = rest.trim_start();
    }
    text
}

#[derive(Clone, Copy)]
pub(crate) enum ScheduleKind {
    Timer,
    Reminder,
}

pub(crate) fn schedule_kind(clause: &str) -> Option<(ScheduleKind, &str)> {
    let lower = clause.to_ascii_lowercase();
    let first = command_start(&lower);
    let start = lower.len() - first.len();
    let timer = [
        "set a timer",
        "start a timer",
        "set the timer",
        "start the timer",
        "set timer",
        "start timer",
    ];
    let (kind, prefix) = if let Some(prefix) = timer.iter().find(|prefix| begins(first, prefix)) {
        (ScheduleKind::Timer, *prefix)
    } else if let Some(prefix) = ["set a", "start a"].iter().find(|prefix| {
        first.strip_prefix(**prefix).is_some_and(|rest| {
            rest.starts_with(' ')
                && rest
                    .split_whitespace()
                    .any(|word| word.trim_end_matches([',', '.', '?', '!']) == "timer")
        })
    }) {
        (ScheduleKind::Timer, *prefix)
    } else if begins(first, "remind me") {
        (ScheduleKind::Reminder, "remind me")
    } else {
        return None;
    };
    Some((kind, clause[start + prefix.len()..].trim()))
}

fn begins(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// A conjunction starts a new clause only when followed by an explicit tool request.
pub(crate) fn clauses(text: &str) -> impl Iterator<Item = &str> {
    let lower = text.to_ascii_lowercase();
    let mut start = 0;
    let mut parts = Vec::new();
    for (at, separator) in lower.match_indices([',', ';', '.', '?', '!']) {
        let remainder = lower[at + separator.len()..].trim_start();
        if remainder.starts_with(char::is_alphabetic) && starts_tool_clause(remainder) {
            parts.push(text[start..at].trim());
            start = at + separator.len();
        }
    }
    // Separate timer labels and reminders from independent requests. Keep
    // conjunctions in the reminder text unless they introduce a known command.
    parts.push(text[start..].trim());
    parts.into_iter().flat_map(|part| {
        let lower = part.to_ascii_lowercase();
        let mut start = 0;
        let mut clauses = Vec::new();
        for (at, separator) in lower.match_indices(" and ") {
            let next = at + separator.len();
            if starts_tool_clause(&lower[next..]) {
                clauses.push(part[start..at].trim());
                start = next;
            }
        }
        clauses.push(part[start..].trim());
        clauses.into_iter()
    })
}

fn starts_tool_clause(text: &str) -> bool {
    let first = command_start(text);
    [
        "set ",
        "start ",
        "remind me",
        "calculate ",
        "compute ",
        "what time",
        "what is ",
        "what's ",
        "tell me the time",
    ]
    .iter()
    .any(|prefix| first.starts_with(prefix))
}
