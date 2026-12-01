use crate::router::{clauses, command_start, read_only, schedule_kind, ReadOnly, ScheduleKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use time::{OffsetDateTime, UtcOffset};

pub(crate) const MAX_TOOL_CALLS: usize = 4;
const MAX_ACTION_SECONDS: u64 = (1 << f64::MANTISSA_DIGITS) - 1;
const MAX_ACTION_TEXT_BYTES: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    Timer { seconds: u64, label: String },
    Reminder { seconds: u64, message: String },
}

#[derive(Clone, Debug, Serialize)]
pub struct ToolOutcome {
    pub name: String,
    pub arguments: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub action: Option<Action>,
}

impl ToolOutcome {
    pub(crate) fn new(name: &str, arguments: Value) -> Self {
        Self {
            name: name.into(),
            arguments,
            result: None,
            error: None,
            action: None,
        }
    }

    pub(crate) fn failed(name: &str, message: impl Into<String>) -> Self {
        let mut outcome = Self::new(name, Value::Null);
        outcome.error = Some(message.into());
        outcome
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ToolRequest {
    Calculate { expression: String },
    LocalTime {},
}

impl ToolRequest {
    pub(crate) fn allowed(&self, permissions: ReadOnly) -> bool {
        match self {
            Self::Calculate { .. } => permissions.calculate,
            Self::LocalTime {} => permissions.local_time,
        }
    }

    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Calculate { .. } => "calculate",
            Self::LocalTime {} => "local_time",
        }
    }

    pub(crate) fn run(self) -> ToolOutcome {
        match self {
            Self::Calculate { expression } => {
                let answer = evaluate(&expression);
                let mut outcome = ToolOutcome::new("calculate", json!({"expression": expression}));
                match answer {
                    Ok(value) => outcome.result = Some(json!({"value": value})),
                    Err(error) => outcome.error = Some(error.into()),
                }
                outcome
            }
            Self::LocalTime {} => {
                let mut outcome = ToolOutcome::new("local_time", json!({}));
                match clock() {
                    Ok(value) => outcome.result = Some(value),
                    Err(error) => outcome.error = Some(error.to_string()),
                }
                outcome
            }
        }
    }
}

/// Verify simple, completely parsed arithmetic against the original speech.
/// On a mismatch, retain the model's attempted expression in the audit trail.
pub(crate) fn verify_calculations(transcript: &str, outcomes: &mut Vec<ToolOutcome>) {
    let expected = clauses(transcript)
        .map(str::to_ascii_lowercase)
        .filter(|clause| read_only(clause).calculate)
        .map(|clause| {
            spoken_calculation(&clause)
                .map(|expression| ToolRequest::Calculate { expression }.run())
        })
        .collect::<Option<Vec<_>>>();
    let Some(expected) = expected.filter(|calls| !calls.is_empty()) else {
        return;
    };
    let attempted: Vec<_> = outcomes
        .iter()
        .filter(|tool| tool.name == "calculate")
        .collect();
    if attempted.len() == expected.len()
        && attempted.iter().zip(&expected).all(|(actual, desired)| {
            actual.result == desired.result && actual.error == desired.error
        })
    {
        return;
    }
    let mut diagnostic = ToolOutcome::failed(
        "tool_plan",
        "The model's arithmetic did not match the transcript; used the verified expression.",
    );
    diagnostic.arguments = json!({"attempted_calculations": attempted});
    outcomes.retain(|tool| tool.name != "calculate");
    outcomes.extend(expected);
    outcomes.push(diagnostic);
}

fn spoken_calculation(clause: &str) -> Option<String> {
    let command = command_start(clause);
    let command = clean_text(command);
    let command = command.strip_suffix(" for me").unwrap_or(command);
    let command = command.strip_suffix(" please").unwrap_or(command);
    let (body, implied) = [
        ("calculate ", None),
        ("compute ", None),
        ("what is ", None),
        ("what's ", None),
        ("how much is ", None),
        ("how many is ", None),
        ("multiply ", Some((" by ", '*'))),
        ("divide ", Some((" by ", '/'))),
        ("add ", Some((" and ", '+'))),
        ("subtract ", Some((" from ", '-'))),
    ]
    .into_iter()
    .find_map(|(prefix, implied)| command.strip_prefix(prefix).map(|body| (body, implied)))?;
    if implied.is_none()
        && body
            .bytes()
            .all(|byte| byte.is_ascii_digit() || b" .+-*/%()\t".contains(&byte))
        && !body.is_empty()
    {
        return Some(body.to_owned());
    }
    let operators = [
        (" multiplied by ", '*'),
        (" divided by ", '/'),
        (" plus ", '+'),
        (" minus ", '-'),
        (" times ", '*'),
    ];
    let (separator, operator) = implied.or_else(|| {
        operators
            .into_iter()
            .find(|(separator, _)| body.contains(separator))
    })?;
    let (left, right) = body.split_once(separator)?;
    let (mut left, mut right) = (operand(left)?, operand(right)?);
    if separator == " from " {
        std::mem::swap(&mut left, &mut right);
    }
    Some(format!("{left} {operator} {right}"))
}

fn operand(text: &str) -> Option<f64> {
    let text = text.trim();
    if let Ok(value) = text.parse::<f64>() {
        return value.is_finite().then_some(value);
    }
    let (sign, text) = text
        .strip_prefix("negative ")
        .map_or((1.0, text), |rest| (-1.0, rest));
    if text == "zero" {
        return Some(0.0);
    }
    let tokens = words(text);
    let (amount, used) = quantity(&tokens)?;
    (used == tokens.len()).then_some(sign * amount)
}

fn clock() -> Result<Value, time::error::IndeterminateOffset> {
    let offset = UtcOffset::current_local_offset()?;
    let now = OffsetDateTime::now_utc().to_offset(offset);
    let h24 = now.hour();
    let h12 = if h24.is_multiple_of(12) { 12 } else { h24 % 12 };
    let period = if h24 < 12 { "AM" } else { "PM" };
    Ok(json!({
        "date": now.date().to_string(),
        "weekday": now.weekday().to_string(),
        "time": format!("{h12}:{:02} {period}", now.minute()),
        "utc_offset": offset.to_string(),
    }))
}

/// Scheduling is authorized by a relative-time request from the transcript.
/// The language model only has access to read-only tools.
pub(crate) fn scheduled(transcript: &str) -> Vec<ToolOutcome> {
    clauses(transcript)
        .filter_map(|clause| {
            let (kind, args) = schedule_kind(clause)?;
            let lower = args.to_ascii_lowercase();
            let outcome = match kind {
                ScheduleKind::Timer => timer(args, &lower).unwrap_or_else(|| {
                    ToolOutcome::failed(
                        "timer",
                        "Say the timer duration in seconds, minutes, hours, or days.",
                    )
                }),
                ScheduleKind::Reminder => reminder(args, &lower).unwrap_or_else(|| {
                    ToolOutcome::failed(
                        "reminder",
                        "Include a reminder message and a relative duration.",
                    )
                }),
            };
            Some(outcome)
        })
        .take(MAX_TOOL_CALLS)
        .collect()
}

fn timer(text: &str, lower: &str) -> Option<ToolOutcome> {
    let duration = lower.strip_prefix("for ").unwrap_or(lower);
    let (seconds, consumed) = parse_duration(duration)?;
    let end = lower.len() - duration.len() + consumed;
    let mut remainder = clean_text(&text[end..]);
    if remainder.eq_ignore_ascii_case("timer") {
        remainder = "";
    } else if remainder
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("timer "))
    {
        remainder = remainder[6..].trim_start();
    }
    let label = if remainder.is_empty() {
        "timer"
    } else {
        let rest_lower = remainder.to_ascii_lowercase();
        let prefix = ["for ", "named ", "called ", "labeled ", "labelled "]
            .iter()
            .find(|prefix| rest_lower.starts_with(**prefix))?;
        valid_label(&remainder[prefix.len()..], MAX_ACTION_TEXT_BYTES)?
    };
    let mut outcome = ToolOutcome::new("timer", json!({"seconds": seconds, "label": label}));
    outcome.action = Some(Action::Timer {
        seconds,
        label: label.into(),
    });
    Some(outcome)
}

fn reminder(text: &str, lower: &str) -> Option<ToolOutcome> {
    let (seconds, message) = if let Some(rest) = lower.strip_prefix("in ") {
        let (seconds, consumed) = parse_duration(rest)?;
        let remainder = clean_text(&text[3 + consumed..]);
        let remainder_lower = remainder.to_ascii_lowercase();
        let message = if remainder_lower.starts_with("to ") {
            &remainder[3..]
        } else {
            remainder
        };
        (seconds, message)
    } else if lower.starts_with("to ") {
        let (index, separator) = lower.rmatch_indices(" in ").next()?;
        let (seconds, consumed) = parse_duration(&lower[index + separator.len()..])?;
        if !clean_text(&lower[index + separator.len() + consumed..]).is_empty() {
            return None;
        }
        (seconds, &text[3..index])
    } else {
        return None;
    };
    let message = valid_label(message, MAX_ACTION_TEXT_BYTES)?;
    if message.eq_ignore_ascii_case("to") {
        return None;
    }
    let mut outcome = ToolOutcome::new("reminder", json!({"seconds": seconds, "message": message}));
    outcome.action = Some(Action::Reminder {
        seconds,
        message: message.into(),
    });
    Some(outcome)
}

fn clean_text(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ",;.!?".contains(c))
}

fn valid_label(text: &str, limit: usize) -> Option<&str> {
    let text = clean_text(text);
    (!text.is_empty() && text.len() <= limit && !text.chars().any(char::is_control)).then_some(text)
}

#[derive(Clone, Copy)]
struct Word<'a> {
    value: &'a str,
    end: usize,
}

fn words(text: &str) -> Vec<Word<'_>> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    let mut push = |start, end| {
        let raw: &str = &text[start..end];
        let value = raw.trim_matches([',', ';', '!', '?']);
        if !value.is_empty() {
            words.push(Word { value, end });
        }
    };
    while let Some((at, ch)) = chars.next() {
        let compound = ch == '-'
            && at > start
            && chars
                .peek()
                .is_some_and(|(_, next)| next.is_ascii_alphabetic());
        if ch.is_whitespace() || compound {
            push(start, at);
            start = at + ch.len_utf8();
        }
    }
    push(start, text.len());
    words
}

fn parse_duration(text: &str) -> Option<(u64, usize)> {
    // A minus sign immediately before a number is different from a hyphenated word.
    if text.trim_start().starts_with('-') {
        return None;
    }
    let words = words(text);
    let (first, count) = quantity(&words)?;
    let unit = multiplier(words.get(count)?.value)?;
    let mut total = first * unit as f64;
    let mut consumed = count + 1;
    let mut last_unit = unit;
    while let Some(rest) = words.get(consumed..) {
        let and = usize::from(rest.first().is_some_and(|word| word.value == "and"));
        let rest = &rest[and..];
        let Some((number, n)) = quantity(rest) else {
            break;
        };
        let Some(unit) = rest.get(n).and_then(|word| multiplier(word.value)) else {
            break;
        };
        if unit >= last_unit {
            return None;
        }
        total += number * unit as f64;
        consumed += and + n + 1;
        last_unit = unit;
    }
    let rounded = total.round();
    (total.is_finite()
        && (1.0..=MAX_ACTION_SECONDS as f64).contains(&rounded)
        && (rounded - total).abs() < 0.000_001)
        .then(|| (rounded as u64, words[consumed - 1].end))
}

fn multiplier(unit: &str) -> Option<u64> {
    match unit.trim_end_matches('.') {
        "second" | "seconds" => Some(1),
        "minute" | "minutes" => Some(60),
        "hour" | "hours" => Some(3_600),
        "day" | "days" => Some(86_400),
        _ => None,
    }
}

fn quantity(words: &[Word<'_>]) -> Option<(f64, usize)> {
    let first = words.first()?.value;
    if first == "half" {
        let article = words
            .get(1)
            .is_some_and(|word| matches!(word.value, "a" | "an"));
        return Some((0.5, if article { 2 } else { 1 }));
    }
    if let Ok(number) = first.parse::<f64>() {
        return (number.is_finite() && number > 0.0).then_some((number, 1));
    }
    let (small, n) = under_hundred(words)?;
    if small <= 9 && words.get(n).is_some_and(|word| word.value == "hundred") {
        let and = usize::from(words.get(n + 1).is_some_and(|word| word.value == "and"));
        if let Some((remainder, m)) = under_hundred(&words[n + 1 + and..]) {
            Some((f64::from(small * 100 + remainder), n + 1 + and + m))
        } else {
            Some((f64::from(small * 100), n + 1))
        }
    } else {
        Some((f64::from(small), n))
    }
}

fn under_hundred(words: &[Word<'_>]) -> Option<(u16, usize)> {
    let first = words.first()?.value;
    let ones = [
        "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    let teens = [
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
    let tens = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    if matches!(first, "a" | "an") {
        return Some((1, 1));
    }
    if let Some(index) = ones.iter().position(|name| *name == first) {
        return Some((index as u16 + 1, 1));
    }
    if let Some(index) = teens.iter().position(|name| *name == first) {
        return Some((index as u16 + 10, 1));
    }
    let base = tens.iter().position(|name| *name == first)? as u16 * 10 + 20;
    let extra = words
        .get(1)
        .and_then(|word| ones.iter().position(|name| *name == word.value));
    Some(extra.map_or((base, 1), |index| (base + index as u16 + 1, 2)))
}

fn evaluate(expression: &str) -> Result<f64, &'static str> {
    if expression.is_empty() || expression.len() > 192 || !expression.is_ascii() {
        return Err("Use an arithmetic expression of up to 192 ASCII characters.");
    }
    let mut parser = Arithmetic {
        remaining: expression,
    };
    let value = parser.expression(0)?;
    if !parser.remaining.trim().is_empty() {
        return Err("Invalid arithmetic expression.");
    }
    Ok(value)
}

struct Arithmetic<'a> {
    remaining: &'a str,
}

impl Arithmetic<'_> {
    fn expression(&mut self, depth: usize) -> Result<f64, &'static str> {
        let mut value = self.term(depth)?;
        while let Some(op) = self.take(b"+-") {
            let right = self.term(depth)?;
            value = finite(if op == b'+' {
                value + right
            } else {
                value - right
            })?;
        }
        Ok(value)
    }

    fn term(&mut self, depth: usize) -> Result<f64, &'static str> {
        let mut value = self.factor(depth)?;
        while let Some(op) = self.take(b"*/%") {
            let right = self.factor(depth)?;
            value = finite(match op {
                b'*' => value * right,
                _ if right == 0.0 => return Err("Division by zero."),
                b'/' => value / right,
                _ => value % right,
            })?;
        }
        Ok(value)
    }

    fn factor(&mut self, depth: usize) -> Result<f64, &'static str> {
        if depth >= 20 {
            return Err("The expression is nested too deeply.");
        }
        if let Some(op) = self.take(b"+-") {
            let value = self.factor(depth + 1)?;
            return Ok(if op == b'-' { -value } else { value });
        }
        if self.take(b"(").is_some() {
            let value = self.expression(depth + 1)?;
            return self
                .take(b")")
                .map(|_| value)
                .ok_or("Missing closing parenthesis.");
        }
        let n = self
            .remaining
            .bytes()
            .take_while(|byte| byte.is_ascii_digit() || *byte == b'.')
            .count();
        let (number, tail) = self.remaining.split_at(n);
        self.remaining = tail;
        finite(number.parse::<f64>().map_err(|_| "Invalid number.")?)
    }

    fn take(&mut self, accepted: &[u8]) -> Option<u8> {
        self.remaining = self.remaining.trim_start();
        let first = *self.remaining.as_bytes().first()?;
        if accepted.contains(&first) {
            self.remaining = &self.remaining[1..];
            Some(first)
        } else {
            None
        }
    }
}

fn finite(value: f64) -> Result<f64, &'static str> {
    value
        .is_finite()
        .then_some(value)
        .ok_or("The result is outside the supported numeric range.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arithmetic_respects_precedence_and_validates_limits() {
        assert_eq!(evaluate(" 2 * -(3 + 4) / 7 "), Ok(-2.0));
        assert_eq!(evaluate("1 / 0"), Err("Division by zero."));
        assert!(evaluate("1; send network request").is_err());
        assert!(evaluate(&format!("{}1{}", "(".repeat(30), ")".repeat(30))).is_err());
    }

    #[test]
    fn a_model_operator_mistranslation_is_corrected_from_the_transcript() {
        let mut output = vec![
            ToolRequest::Calculate {
                expression: "7 + 8".into(),
            }
            .run(),
            ToolRequest::Calculate {
                expression: "9 + 1".into(),
            }
            .run(),
        ];
        verify_calculations(
            "Calculate seven times eight and calculate nine plus one",
            &mut output,
        );
        assert_eq!(output[0].result, Some(json!({"value":56.0})));
        assert_eq!(output[1].result, Some(json!({"value":10.0})));
        assert_eq!(output[2].name, "tool_plan");
        assert!(output[2].error.is_some());
        assert_eq!(
            spoken_calculation("what is one hundred divided by eight"),
            Some("100 / 8".into())
        );
        assert_eq!(
            spoken_calculation("subtract twelve from twenty-three"),
            Some("23 - 12".into())
        );
    }

    #[test]
    fn relative_schedules_keep_labels_and_split_only_explicit_commands() {
        let output = scheduled("Please start a timer for one minute and thirty seconds for pasta and remind me in half an hour to feed Luna and Milo.");
        assert_eq!(
            output[0].action,
            Some(Action::Timer {
                seconds: 90,
                label: "pasta".into()
            })
        );
        assert_eq!(
            output[1].action,
            Some(Action::Reminder {
                seconds: 1800,
                message: "feed Luna and Milo".into()
            })
        );
        assert_eq!(
            scheduled("Remind me to Check Tea in twenty-five seconds")[0].action,
            Some(Action::Reminder {
                seconds: 25,
                message: "Check Tea".into()
            })
        );
        assert_eq!(
            scheduled("Remind me tomorrow to take the bin out")[0].action,
            None
        );
        assert_eq!(scheduled("Set a timer for -5 seconds")[0].action, None);
        assert_eq!(
            scheduled("Set a timer for one minute and -5 seconds")[0].action,
            None
        );
        assert_eq!(
            scheduled("Set a twenty-five-second timer for Pasta")[0].action,
            Some(Action::Timer {
                seconds: 25,
                label: "Pasta".into()
            })
        );
        assert_eq!(
            scheduled("Set a timer for .5 minutes")[0].action,
            Some(Action::Timer {
                seconds: 30,
                label: "timer".into()
            })
        );
        assert!(scheduled("How do I set a timer for ten seconds?").is_empty());
    }
}
