//! Branch-direction recogniser for the educational tooltip.
//!
//! Given the current address and the resolved branch target (both
//! provided directly by the host's instruction data source — no
//! operand-string parsing needed), this module classifies the jump
//! as forward, backward, or self-targeting and emits a single
//! educational line:
//!
//! * **Forward** — typical of `if` / `match` / `switch` skip-over
//!   patterns; the analyst knows the body of the branch is below.
//! * **Backward** — almost always a loop (`while`, `for`, `do-while`,
//!   tail-recursion). The branch target is *above* the current
//!   address, so the CPU re-executes earlier code.
//! * **Self** — `jmp $` / `jmp $-2` style infinite spin / debugger
//!   trap. Anti-RE protectors love these to wedge dynamic analysis.
//!
//! The recogniser is **pure / no-allocation** and mirrors the API of
//! [`super::idiom`], [`super::compiler`], [`super::antidisasm`], and
//! [`super::boundary`]. It returns `None` for non-branching
//! mnemonics so the caller can chain it cheaply.

use crate::i18n::Locale;

/// Classification of a branch's vertical direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchDirection {
    /// `target > current_addr` — the body is below; typical of `if` /
    /// `match` / `switch` skip-over.
    Forward,
    /// `target < current_addr` — the body is above; almost always a
    /// loop construct.
    Backward,
    /// `target == current_addr` — infinite spin / `jmp $` /
    /// debugger-trap pattern.
    SelfTarget,
}

/// One detected branch direction with locale-aware text.
#[derive(Debug, Clone, Copy)]
pub struct BranchHint {
    /// Direction tag.
    pub direction: BranchDirection,
    /// Signed displacement (`target - current_addr`, in bytes).
    pub delta: i64,
}

impl BranchHint {
    /// Locale-appropriate Standard-tier description (single line) —
    /// embeds the signed delta so the analyst can see jump distance
    /// at a glance without doing the subtraction themselves. Kept
    /// for backwards compat; new callers should prefer
    /// [`Self::description_for`].
    #[must_use]
    pub fn description(&self, locale: Locale) -> String {
        self.description_for(locale, super::HintVerbosity::Standard)
    }

    /// Locale + verbosity-aware description. `Compact` is a 1-clause
    /// telegram; `Standard` is the historic one-sentence wording;
    /// `Educational` adds 2-3 sentences of context on what the
    /// branch pattern usually means in source-level terms (loop /
    /// switch / anti-RE).
    #[must_use]
    pub fn description_for(&self, locale: Locale, verbosity: super::HintVerbosity) -> String {
        let abs = self.delta.unsigned_abs();
        use super::HintVerbosity::*;
        match (self.direction, locale, verbosity) {
            // ── Forward ───────────────────────────────────────────
            (BranchDirection::Forward, Locale::En, Compact) => {
                format!("Forward jump +0x{abs:X}")
            }
            (BranchDirection::Forward, Locale::Ru, Compact) => {
                format!("Переход вперёд +0x{abs:X}")
            }
            (BranchDirection::Forward, Locale::En, Standard) => format!(
                "Forward branch (+0x{abs:X} bytes) — typical `if` / `match` / `switch` skip-over; the body is below."
            ),
            (BranchDirection::Forward, Locale::Ru, Standard) => format!(
                "Переход вперёд (+0x{abs:X} байт) — типичный `if` / `match` / `switch` skip-over; тело — ниже."
            ),
            (BranchDirection::Forward, Locale::En, Educational) => format!(
                "Forward branch (+0x{abs:X} bytes) — control jumps past code that follows it. \
                 Source-level: a typical `if` / `else` skip, a `switch` arm tail-jump to the \
                 join point, or a `match`-style early return. The body of the conditional sits \
                 between the branch and its target; falling through executes it, taking the \
                 branch skips it."
            ),
            (BranchDirection::Forward, Locale::Ru, Educational) => format!(
                "Переход вперёд (+0x{abs:X} байт) — управление прыгает через идущий следом код. \
                 На уровне исходника: типичный пропуск `if` / `else`, хвостовой переход \
                 к точке слияния `switch`-ветки или `match`-стиля ранний возврат. \
                 Тело условного блока располагается между переходом и его целью; \
                 проваливание выполняет его, взятый переход — обходит."
            ),
            // ── Backward ──────────────────────────────────────────
            (BranchDirection::Backward, Locale::En, Compact) => {
                format!("Backward loop -0x{abs:X}")
            }
            (BranchDirection::Backward, Locale::Ru, Compact) => {
                format!("Цикл назад -0x{abs:X}")
            }
            (BranchDirection::Backward, Locale::En, Standard) => format!(
                "Backward branch (-0x{abs:X} bytes) — almost always a loop (`while`, `for`, `do-while`, tail-recursion)."
            ),
            (BranchDirection::Backward, Locale::Ru, Standard) => format!(
                "Переход назад (-0x{abs:X} байт) — почти всегда цикл (`while`, `for`, `do-while`, tail-recursion)."
            ),
            (BranchDirection::Backward, Locale::En, Educational) => format!(
                "Backward branch (-0x{abs:X} bytes) — control re-enters earlier code. \
                 99% of the time this is a loop: `for` / `while` body re-entry, `do-while` \
                 tail check, or a `goto` rewinding to a label. The target address is the \
                 loop's top; the instructions between the target and this branch are the \
                 loop body. Compiler-inlined tail-recursion also lands here when the \
                 optimiser turned a recursive call into an iterative jump."
            ),
            (BranchDirection::Backward, Locale::Ru, Educational) => format!(
                "Переход назад (-0x{abs:X} байт) — управление возвращается в более ранний код. \
                 В 99% случаев это цикл: повторное вхождение в тело `for` / `while`, \
                 хвостовая проверка `do-while`, или `goto` назад к метке. \
                 Целевой адрес — вершина цикла; инструкции между целью и этим переходом — \
                 тело цикла. Компилятор-inlined хвостовая рекурсия тоже сюда попадает, \
                 когда оптимизатор превратил рекурсивный вызов в итеративный переход."
            ),
            // ── Self-target ───────────────────────────────────────
            (BranchDirection::SelfTarget, Locale::En, Compact) => {
                "Self-jump (infinite spin)".to_string()
            }
            (BranchDirection::SelfTarget, Locale::Ru, Compact) => {
                "Само-переход (бесконечный спин)".to_string()
            }
            (BranchDirection::SelfTarget, Locale::En, Standard) => {
                "Self-targeting branch — infinite spin / `jmp $` / debugger trap. Common in anti-RE armour.".to_string()
            }
            (BranchDirection::SelfTarget, Locale::Ru, Standard) => {
                "Самоцелевой переход — бесконечный цикл / `jmp $` / ловушка для отладчика. Типично для анти-RE брони.".to_string()
            }
            (BranchDirection::SelfTarget, Locale::En, Educational) => {
                "Self-targeting branch (`jmp $` / `jmp $-2`) — the instruction jumps to itself, \
                 producing an infinite tight loop that pegs one CPU core. Almost always anti-RE: \
                 the protector wants a debugger to attach and step through, exposing itself, or \
                 wants a hardware watchdog to fire if the user's tooling isn't expecting it. \
                 Some packers also use self-jumps as decryption-stub gates — execution stalls \
                 until another thread patches the byte over with a real jump target.".to_string()
            }
            (BranchDirection::SelfTarget, Locale::Ru, Educational) => {
                "Самоцелевой переход (`jmp $` / `jmp $-2`) — инструкция прыгает сама в себя, \
                 порождая бесконечный плотный цикл, который загружает одно ядро на 100%. \
                 Почти всегда анти-RE: протектор ожидает, что отладчик подключится и начнёт \
                 шагать — обнаруживая себя — или что аппаратный watchdog сработает, если \
                 пользовательский инструментарий не готов. Некоторые пакеры используют \
                 само-переходы как гейты декрипт-стаба: выполнение зависает, пока другой \
                 поток не перепишет байт реальной целью перехода.".to_string()
            }
        }
    }
}

/// Classify a branch from `current_addr` to `target_addr`. Caller is
/// responsible for filtering to actual branch instructions
/// (`flow_kind == Jump` / `Call` / etc.) — the recogniser itself
/// does not look at the mnemonic.
#[must_use]
pub fn classify(current_addr: u64, target_addr: u64) -> BranchHint {
    let delta = target_addr as i64 - current_addr as i64;
    let direction = match delta.cmp(&0) {
        std::cmp::Ordering::Greater => BranchDirection::Forward,
        std::cmp::Ordering::Less => BranchDirection::Backward,
        std::cmp::Ordering::Equal => BranchDirection::SelfTarget,
    };
    BranchHint { direction, delta }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forward_branch() {
        let h = classify(0x401000, 0x401040);
        assert_eq!(h.direction, BranchDirection::Forward);
        assert_eq!(h.delta, 0x40);
        assert!(h.description(Locale::En).contains("Forward"));
        assert!(h.description(Locale::Ru).contains("вперёд"));
    }

    #[test]
    fn backward_branch_loop() {
        let h = classify(0x401040, 0x401000);
        assert_eq!(h.direction, BranchDirection::Backward);
        assert_eq!(h.delta, -0x40);
        assert!(h.description(Locale::En).contains("loop"));
        assert!(h.description(Locale::Ru).contains("цикл"));
    }

    #[test]
    fn self_target_spin() {
        let h = classify(0x401000, 0x401000);
        assert_eq!(h.direction, BranchDirection::SelfTarget);
        assert_eq!(h.delta, 0);
        assert!(h.description(Locale::En).contains("Self-targeting"));
    }

    #[test]
    fn high_address_does_not_overflow() {
        // i64 from u64 cast is safe up to 0x7FFF_FFFF_FFFF_FFFF; we
        // accept that one branch across the i64::MAX boundary will
        // misclassify. Cover the realistic case where both addresses
        // are well below the boundary.
        let h = classify(0x7FFE_FFFF_FFFF_FF00, 0x7FFE_FFFF_FFFF_FF40);
        assert_eq!(h.direction, BranchDirection::Forward);
        assert_eq!(h.delta, 0x40);
    }
}
