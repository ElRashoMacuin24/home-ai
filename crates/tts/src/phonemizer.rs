use crate::TtsError;
use libloading::Library;
use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    path::Path,
};
use unicode_normalization::UnicodeNormalization;

type Initialize = unsafe extern "C" fn(c_int, c_int, *const c_char, c_int) -> c_int;
type SetVoice = unsafe extern "C" fn(*const c_char) -> c_int;
type TextToPhonemes =
    unsafe extern "C" fn(*mut *const c_void, c_int, c_int, *mut c_int) -> *const c_char;
type Terminate = unsafe extern "C" fn() -> c_int;

const SYNCHRONOUS: c_int = 2;
const DONT_EXIT: c_int = 0x8000;
const UTF8: c_int = 1;
const IPA: c_int = 2;
const SENTENCE: c_int = 0x0008_0000;
const CLAUSE: c_int = 0x0004_0000;
const CLAUSE_MASK: c_int = 0x000f_ffff;
const COMMA_INTONATION: c_int = 0x1000;
const QUESTION_INTONATION: c_int = 0x2000;
const EXCLAMATION_INTONATION: c_int = 0x3000;
const PERIOD: c_int = SENTENCE | 40;
const QUESTION: c_int = SENTENCE | QUESTION_INTONATION | 40;
const EXCLAMATION: c_int = SENTENCE | EXCLAMATION_INTONATION | 45;
const COMMA: c_int = CLAUSE | COMMA_INTONATION | 20;
const COLON: c_int = CLAUSE | 30;
const SEMICOLON: c_int = CLAUSE | COMMA_INTONATION | 30;

/// eSpeak has process-global state. The dedicated synthesis worker creates
/// one phonemizer and only its synthesis thread calls these functions.
pub(crate) struct Phonemizer {
    _library: Library,
    convert: TextToPhonemes,
    terminate: Terminate,
}

impl Phonemizer {
    pub(crate) fn load(directory: &Path, language: &str) -> Result<Self, TtsError> {
        let binary = directory.join(if cfg!(windows) {
            "bin/espeak-ng.dll"
        } else if cfg!(target_os = "linux") {
            "lib/libespeak-ng.so.1"
        } else {
            return Err(TtsError::Worker(
                "the bundled Piper phonemizer supports Windows and Linux".into(),
            ));
        });
        let binary = binary.canonicalize().map_err(|error| {
            TtsError::Worker(format!(
                "could not find phonemizer {} ({error}); install the Piper speech runtime",
                binary.display()
            ))
        })?;
        let data_path = directory.join("share");
        let data = CString::new(data_path.to_string_lossy().as_bytes())
            .map_err(|_| TtsError::Worker("phonemizer data path contains NUL".into()))?;
        let language = CString::new(language)
            .map_err(|_| TtsError::Worker("invalid model language".into()))?;

        // The setup scripts pin the eSpeak companion that provides these C exports.
        // The symbols live as long as _library.
        let (library, initialize, set_voice, convert, terminate) = unsafe {
            let library = Library::new(&binary).map_err(load_error)?;
            let initialize: Initialize =
                *library.get(b"espeak_Initialize\0").map_err(load_error)?;
            let set_voice: SetVoice = *library
                .get(b"espeak_SetVoiceByName\0")
                .map_err(load_error)?;
            let convert: TextToPhonemes = *library
                .get(b"espeak_TextToPhonemesWithTerminator\0")
                .map_err(load_error)?;
            let terminate: Terminate = *library.get(b"espeak_Terminate\0").map_err(load_error)?;
            (library, initialize, set_voice, convert, terminate)
        };

        // Both arguments are NUL-terminated C strings valid for the calls.
        let rate = unsafe { initialize(SYNCHRONOUS, 0, data.as_ptr(), DONT_EXIT) };
        if rate <= 0 {
            return Err(TtsError::Worker(format!(
                "eSpeak could not read {}",
                data_path.display()
            )));
        }
        let result = Self {
            _library: library,
            convert,
            terminate,
        };
        if unsafe { set_voice(language.as_ptr()) } != 0 {
            return Err(TtsError::Worker(format!(
                "eSpeak voice {} unavailable",
                language.to_string_lossy()
            )));
        }
        Ok(result)
    }

    pub(crate) fn phonemes(&mut self, text: &str) -> Result<Vec<Vec<i32>>, TtsError> {
        let input = CString::new(text).map_err(|_| TtsError::InvalidText)?;
        let mut cursor = input.as_ptr().cast::<c_void>();
        let mut sentences = Vec::new();
        let mut sentence = Vec::new();
        while !cursor.is_null() {
            let before = cursor;
            let mut terminator = 0;
            // The input is a live, NUL-terminated UTF-8 C string. eSpeak moves
            // the cursor within that allocation and owns the returned string.
            let output = unsafe { (self.convert)(&mut cursor, UTF8, IPA, &mut terminator) };
            if output.is_null() || cursor == before {
                return Err(TtsError::Worker(
                    "eSpeak could not phonemize the text".into(),
                ));
            }
            let phonemes = unsafe { CStr::from_ptr(output) }
                .to_str()
                .map_err(|_| TtsError::Worker("eSpeak returned invalid UTF-8".into()))?;
            append_clause(&mut sentence, phonemes, terminator);
            if terminator & SENTENCE != 0 && !sentence.is_empty() {
                sentences.push(std::mem::take(&mut sentence));
            }
        }
        if !sentence.is_empty() {
            sentences.push(sentence);
        }
        Ok(sentences)
    }
}

impl Drop for Phonemizer {
    fn drop(&mut self) {
        // This instance initialized the library and no other thread uses it.
        unsafe { (self.terminate)() };
    }
}

fn append_clause(sentence: &mut Vec<i32>, phonemes: &str, terminator: c_int) {
    let mut language_flag = false;
    for phoneme in phonemes.nfd() {
        match phoneme {
            '(' => language_flag = true,
            ')' => language_flag = false,
            _ if !language_flag => sentence.push(phoneme as i32),
            _ => {}
        }
    }
    let punctuation = match terminator & CLAUSE_MASK {
        PERIOD => '.',
        QUESTION => '?',
        EXCLAMATION => '!',
        COMMA => ',',
        COLON => ':',
        SEMICOLON => ';',
        _ => return,
    };
    sentence.push(punctuation as i32);
    if terminator & SENTENCE == 0 {
        sentence.push(' ' as i32);
    }
}

fn load_error(error: libloading::Error) -> TtsError {
    TtsError::Worker(format!("could not load eSpeak: {error}"))
}
