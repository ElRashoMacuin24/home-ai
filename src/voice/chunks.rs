#[derive(Default)]
pub struct SpeechChunks {
    pending: String,
    started: bool,
}

impl SpeechChunks {
    pub fn push(&mut self, token: &str) {
        self.pending.push_str(token);
    }

    pub fn next(&mut self, final_chunk: bool) -> Option<String> {
        let mut text = self.pending.trim_start();
        if let Some((number, rest)) = text.split_once('.') {
            if !number.is_empty()
                && number.len() <= 2
                && number.bytes().all(|byte| byte.is_ascii_digit())
                && rest.starts_with(' ')
            {
                text = rest.trim_start();
            }
        }
        let leading = self.pending.len() - text.len();
        let limit = if self.started { 165 } else { 92 };
        let mut last_space = None;
        let mut boundary = None;
        for (index, character) in text.char_indices() {
            let after = index + character.len_utf8();
            let next = text[after..].chars().next();
            let sentence = matches!(character, '!' | '?' | '\n')
                || character == '.'
                    && (next.is_some_and(char::is_whitespace) || next.is_none() && final_chunk);
            let early_clause = !self.started
                && index >= 22
                && matches!(character, ',' | ':' | ';')
                && next.is_some_and(char::is_whitespace);
            if sentence || early_clause {
                boundary = Some(after);
                break;
            }
            if character.is_whitespace() {
                last_space = Some(index);
            }
            if index >= limit {
                boundary = Some(
                    last_space
                        .filter(|space| *space >= limit / 2)
                        .unwrap_or(index),
                );
                break;
            }
        }
        let end = leading + boundary.or(final_chunk.then_some(text.len()))?;
        self.pending.drain(..leading);
        let segment: String = self.pending.drain(..end - leading).collect();
        let segment = segment.trim();
        if segment.is_empty() {
            return None;
        }
        self.started = true;
        Some(segment.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_clause_streams_and_decimal_stays_intact() {
        let mut chunks = SpeechChunks::default();
        chunks.push(" Start with 2.");
        assert!(chunks.next(false).is_none());
        chunks.push("5 cups of warm water, ");
        assert_eq!(
            chunks.next(false).as_deref(),
            Some("Start with 2.5 cups of warm water,")
        );
        chunks.push("then stir. Let it cool.");
        assert_eq!(chunks.next(false).as_deref(), Some("then stir."));
        assert_eq!(chunks.next(true).as_deref(), Some("Let it cool."));
    }

    #[test]
    fn numbered_list_marker_is_never_spoken_as_its_own_chunk() {
        let mut chunks = SpeechChunks::default();
        chunks.push("1. ");
        assert!(chunks.next(false).is_none());
        chunks.push("Close the tap. ");
        assert_eq!(chunks.next(false).as_deref(), Some("Close the tap."));
    }
}
