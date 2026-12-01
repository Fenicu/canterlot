//! Словарь головы `e2e` и детокенизация без sentencepiece.
//!
//! В `e2e_vocab.txt` по куску SentencePiece на строку в порядке id; у
//! токенизатора выключен byte fallback, поэтому маркер начала слова `▁`
//! заменяется пробелом, а ведущий пробел срезается. Слова для живого
//! алгоритма строятся по тем же кускам: слово начинается с `▁`, время слова —
//! кадры его первого и последнего токена.

use crate::live::Word;

use super::rnnt::Token;

/// Маркер начала слова у SentencePiece.
pub const WORD_MARK: char = '▁';

#[derive(Clone)]
pub struct Vocab {
    pieces: Vec<String>,
}

impl Vocab {
    /// Прочитать словарь: одна строка — один кусок.
    pub fn load(path: &std::path::Path) -> Result<Vocab, String> {
        let text =
            std::fs::read_to_string(path).map_err(|e| format!("vocab {}: {e}", path.display()))?;
        let pieces: Vec<String> = text.lines().map(str::to_owned).collect();
        if pieces.is_empty() {
            return Err("vocab is empty".into());
        }
        Ok(Vocab { pieces })
    }

    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Текст всех токенов: `▁` — пробел, ведущий пробел срезан.
    pub fn text(&self, tokens: &[Token]) -> String {
        let mut text = String::new();
        for token in tokens {
            match self.pieces.get(token.id as usize) {
                Some(piece) => text.push_str(&piece.replace(WORD_MARK, " ")),
                None => text.push('\u{fffd}'),
            }
        }
        text.strip_prefix(' ').unwrap_or(&text).to_owned()
    }

    /// Слова с временем в миллисекундах: `t0` — кадр первого куска, `t1` —
    /// кадр последнего плюс один, умноженные на длину кадра энкодера.
    pub fn words(&self, tokens: &[Token], frame_ms: i64) -> Vec<Word> {
        let mut words: Vec<Word> = Vec::new();
        for token in tokens {
            let Some(piece) = self.pieces.get(token.id as usize) else {
                continue;
            };
            let starts_word = piece.contains(WORD_MARK);
            let text = piece.replace(WORD_MARK, "");
            if starts_word || words.last().is_none() {
                words.push(Word {
                    t0_ms: token.frame as i64 * frame_ms,
                    t1_ms: (token.frame as i64 + 1) * frame_ms,
                    text,
                });
            } else if let Some(word) = words.last_mut() {
                word.text.push_str(&text);
                word.t1_ms = (token.frame as i64 + 1) * frame_ms;
            }
        }
        words.retain(|word| !word.text.is_empty());
        words
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocab(pieces: &[&str]) -> Vocab {
        Vocab {
            pieces: pieces.iter().map(|p| (*p).to_owned()).collect(),
        }
    }

    fn token(id: u32, frame: u32) -> Token {
        Token { id, frame }
    }

    #[test]
    fn text_replaces_word_mark_with_space_and_trims_the_lead() {
        let v = vocab(&["<unk>", "▁", "при", "вет", "▁ми", "р"]);
        let text = v.text(&[
            token(1, 0),
            token(2, 1),
            token(3, 2),
            token(4, 4),
            token(5, 5),
        ]);
        assert_eq!(text, "привет мир");
    }

    #[test]
    fn words_start_at_space_piece() {
        let v = vocab(&["<unk>", "▁", "при", "вет", "▁ми", "р"]);
        let words = v.words(
            &[
                token(1, 0),
                token(2, 1),
                token(3, 2),
                token(4, 4),
                token(5, 5),
            ],
            40,
        );
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "привет");
        assert_eq!((words[0].t0_ms, words[0].t1_ms), (0, 3 * 40));
        assert_eq!(words[1].text, "мир");
        assert_eq!((words[1].t0_ms, words[1].t1_ms), (4 * 40, 6 * 40));
    }

    #[test]
    fn words_keep_a_leading_piece_without_mark() {
        let v = vocab(&["<unk>", "▁", "а", "б"]);
        let words = v.words(&[token(2, 2), token(3, 3)], 40);
        assert_eq!(words.len(), 1);
        assert_eq!(words[0].text, "аб");
        assert_eq!((words[0].t0_ms, words[0].t1_ms), (80, 4 * 40));
    }

    #[test]
    fn unknown_ids_become_replacement_characters() {
        let v = vocab(&["<unk>", "▁а"]);
        assert_eq!(v.text(&[token(9, 0)]), "\u{fffd}");
    }
}
