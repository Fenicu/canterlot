//! Жадный RNN-T для головы `e2e`.
//!
//! Правила из спецификации: счётчик max_symbols растёт на 1, когда кадр не
//! сдвинулся, и сбрасывается в 1 при сдвиге; на третьем символе кадр
//! принудительно закрывается. Пустая метка — `vocab_size`, повторы меток не
//! склеиваются. Соединение считается пачкой по кадрам до первого непустого:
//! так же, как эталон `gigaam_ref.py`.
//!
//! Предиктор и соединение — два trait-объекта, чтобы жадный цикл проверялся
//! подделками без ONNX Runtime. Выход предиктора живёт между ними: настоящая
//! пара делит состояние, подделки его игнорируют.

/// Сколько кадров за один прогон соединения (как в эталоне).
pub const WINDOW: usize = 8;

/// Метка с кадром выдачи; кадры — 40-мс бины эмиссии.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub id: u32,
    pub frame: u32,
}

/// Предиктор RNN-T: `step` прогоняет его с меткой (`None` — начало) и
/// запоминает выход для соединения.
pub trait Predictor {
    fn step(&mut self, label: Option<u32>) -> Result<(), String>;

    /// Жадный разбор выдал метку. Потоковому предиктору это нужно, чтобы на
    /// границе шага не переиспользовать предсказание, посчитанное до метки.
    fn emitted(&mut self, _label: u32) {}
}

/// Соединение RNN-T: логиты `[кадр][словарь]` для текущего выхода предиктора.
pub trait Joint {
    fn logits(&mut self, enc_frames: &[&[f32]]) -> Result<Vec<Vec<f32>>, String>;
}

/// Жадный разбор кадров энкодера. `frame_offset` — номер первого кадра в
/// общем счёте эмиссии.
pub fn greedy(
    enc: &[Vec<f32>],
    frame_offset: u32,
    blank: u32,
    max_symbols: u32,
    pred: &mut dyn Predictor,
    joint: &mut dyn Joint,
) -> Result<Vec<Token>, String> {
    greedy_with_window(enc, frame_offset, blank, max_symbols, WINDOW, pred, joint)
}

/// То же с явным размером пачки: тест сравнивает пачку в 8 кадров с поштучным
/// прогоном при одинаковом результате.
pub fn greedy_with_window(
    enc: &[Vec<f32>],
    frame_offset: u32,
    blank: u32,
    max_symbols: u32,
    window: usize,
    pred: &mut dyn Predictor,
    joint: &mut dyn Joint,
) -> Result<Vec<Token>, String> {
    let n_valid = enc.len();
    let window = window.max(1);
    let mut tokens = Vec::new();
    let mut position = 0usize;
    let mut repeats = 0u32;
    let mut prev: Option<u32> = None;
    let mut have_pred = false;
    while position < n_valid {
        if !have_pred {
            pred.step(prev)?;
            have_pred = true;
        }
        let count = window.min(n_valid - position);
        let frames: Vec<&[f32]> = enc[position..position + count]
            .iter()
            .map(Vec::as_slice)
            .collect();
        let logits = joint.logits(&frames)?;
        if logits.len() != count {
            return Err(format!(
                "joint returned {} frames for a window of {count}",
                logits.len()
            ));
        }
        let mut delta = None;
        let mut label = blank;
        for (index, row) in logits.iter().enumerate() {
            let (id, _) = argmax(row);
            if id != blank as usize {
                delta = Some(index);
                label = id as u32;
                break;
            }
        }
        let Some(delta) = delta else {
            position += count;
            repeats = 0;
            continue;
        };
        position += delta;
        repeats = if delta == 0 { repeats + 1 } else { 1 };
        tokens.push(Token {
            id: label,
            frame: frame_offset + position as u32,
        });
        pred.emitted(label);
        prev = Some(label);
        have_pred = false;
        if repeats >= max_symbols {
            position += 1;
            repeats = 0;
        }
    }
    Ok(tokens)
}

/// Индекс максимума и сам максимум; пустой ряд — пустая метка.
pub fn argmax(row: &[f32]) -> (usize, f32) {
    let mut best = 0usize;
    let mut value = f32::NEG_INFINITY;
    for (index, candidate) in row.iter().enumerate() {
        if *candidate > value {
            best = index;
            value = *candidate;
        }
    }
    (best, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    const BLANK: u32 = 4;
    const CLASSES: usize = 16;

    /// Кадры энкодера: первый элемент кадра — его номер, чтобы подделка
    /// соединения понимала, какой кадр перед ней.
    fn frames(count: usize) -> Vec<Vec<f32>> {
        (0..count).map(|index| vec![index as f32, 0.0]).collect()
    }

    /// Подделка предиктора: помнит метки, с которыми её позвали.
    #[derive(Default)]
    struct FakePredictor {
        labels: Vec<Option<u32>>,
        emitted: Vec<u32>,
    }

    impl Predictor for FakePredictor {
        fn step(&mut self, label: Option<u32>) -> Result<(), String> {
            self.labels.push(label);
            Ok(())
        }

        fn emitted(&mut self, label: u32) {
            self.emitted.push(label);
        }
    }

    /// Подделка соединения: метка кадра берётся из скрипта по номеру кадра.
    /// `always` — метка повторяется на каждом вызове, иначе только на первом
    /// появлении кадра в пачке (как настоящая голова после эмиссии).
    struct FakeJoint {
        script: Box<dyn Fn(usize) -> u32>,
        always: bool,
        seen: BTreeSet<usize>,
        calls: Vec<usize>,
    }

    impl FakeJoint {
        fn new(always: bool, script: impl Fn(usize) -> u32 + 'static) -> FakeJoint {
            FakeJoint {
                script: Box::new(script),
                always,
                seen: BTreeSet::new(),
                calls: Vec::new(),
            }
        }
    }

    impl Joint for FakeJoint {
        fn logits(&mut self, enc_frames: &[&[f32]]) -> Result<Vec<Vec<f32>>, String> {
            self.calls.push(enc_frames.len());
            // Кадр после выданной метки в этой пачке ещё не считается
            // просмотренным: жадный цикл спросит его снова с новой меткой.
            let mut emitted = false;
            Ok(enc_frames
                .iter()
                .map(|frame| {
                    let index = frame[0] as usize;
                    let fresh = !self.seen.contains(&index);
                    let label = if !emitted && (self.always || fresh) {
                        (self.script)(index)
                    } else {
                        BLANK
                    };
                    if !emitted && label != BLANK {
                        self.seen.insert(index);
                        emitted = true;
                    }
                    // Словарь шире меток подделки: пустая метка — BLANK.
                    let mut row = vec![-1.0f32; CLASSES];
                    row[label as usize] = 1.0;
                    row
                })
                .collect())
        }
    }

    fn run(window: usize, count: usize, joint: &mut FakeJoint) -> Vec<Token> {
        let enc = frames(count);
        let mut pred = FakePredictor::default();
        greedy_with_window(&enc, 100, BLANK, 3, window, &mut pred, joint).unwrap()
    }

    #[test]
    fn greedy_max_symbols_forces_frame_at_three() {
        let mut joint = FakeJoint::new(true, |_| 7);
        let tokens = run(WINDOW, 3, &mut joint);
        let ids: Vec<u32> = tokens.iter().map(|t| t.id).collect();
        let numbers: Vec<u32> = tokens.iter().map(|t| t.frame - 100).collect();
        assert_eq!(ids, vec![7; 9]);
        assert_eq!(numbers, vec![0, 0, 0, 1, 1, 1, 2, 2, 2]);
    }

    #[test]
    fn greedy_blank_is_vocab_size() {
        // Метка, равная vocab_size, — пустая: соединение её не выдаёт.
        let mut joint = FakeJoint::new(true, |_| BLANK);
        assert!(run(WINDOW, 4, &mut joint).is_empty());
        let mut joint = FakeJoint::new(true, |_| BLANK + 1);
        assert_eq!(run(WINDOW, 1, &mut joint).len(), 3);
    }

    #[test]
    fn greedy_batched_equals_scalar() {
        let script = |index: usize| 5 + (index as u32 % 7);
        let batched = run(WINDOW, 20, &mut FakeJoint::new(false, script));
        let scalar = run(1, 20, &mut FakeJoint::new(false, script));
        assert_eq!(batched, scalar);
        assert!(!batched.is_empty());
        let numbers: Vec<u32> = batched.iter().map(|t| t.frame - 100).collect();
        assert_eq!(numbers, (0..20).collect::<Vec<u32>>());
    }

    #[test]
    fn greedy_does_not_collapse_repeats() {
        // Два разных кадра с одной меткой — два токена, а не один.
        let mut joint = FakeJoint::new(false, |index| if index < 2 { 5 } else { BLANK });
        let tokens = run(WINDOW, 3, &mut joint);
        assert_eq!(
            tokens,
            vec![Token { id: 5, frame: 100 }, Token { id: 5, frame: 101 }]
        );
    }

    #[test]
    fn greedy_steps_predictor_with_previous_label() {
        let enc = frames(3);
        let mut pred = FakePredictor::default();
        let mut joint = FakeJoint::new(false, |index| if index == 0 { 5 } else { BLANK });
        greedy(&enc, 0, BLANK, 3, &mut pred, &mut joint).unwrap();
        // Первый шаг — с начала (без метки), второй — с уже выданной меткой.
        assert_eq!(pred.labels.first(), Some(&None));
        assert_eq!(pred.labels.get(1), Some(&Some(5)));
    }

    #[test]
    fn greedy_tells_the_predictor_about_every_token() {
        let enc = frames(3);
        let mut pred = FakePredictor::default();
        let mut joint = FakeJoint::new(false, |index| if index == 1 { 6 } else { BLANK });
        let tokens = greedy(&enc, 0, BLANK, 3, &mut pred, &mut joint).unwrap();
        let ids: Vec<u32> = tokens.iter().map(|token| token.id).collect();
        assert_eq!(
            pred.emitted, ids,
            "каждый выданный токен доходит до предиктора"
        );
    }

    #[test]
    fn greedy_rejects_short_joint_output() {
        struct Short;
        impl Joint for Short {
            fn logits(&mut self, _: &[&[f32]]) -> Result<Vec<Vec<f32>>, String> {
                Ok(Vec::new())
            }
        }
        struct Null;
        impl Predictor for Null {
            fn step(&mut self, _: Option<u32>) -> Result<(), String> {
                Ok(())
            }
        }
        let enc = frames(2);
        let error = greedy(&enc, 0, BLANK, 3, &mut Null, &mut Short).unwrap_err();
        assert!(error.contains("joint returned"), "{error}");
    }
}
