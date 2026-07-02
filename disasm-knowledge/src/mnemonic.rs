//! Educational mnemonic explainer for the x86 / x86-64 instruction set.
//!
//! Powers the optional `What it does:` and `Watch out:` lines in the
//! instruction hover tooltip. The goal is *learning while you work* —
//! a beginner reading a disassembly listing should pick up what each
//! opcode means without tabbing out to a reference manual, AND get
//! warned about the common anti-debug / anti-disasm / obfuscation
//! tricks built around that opcode.
//!
//! Coverage targets ~95 % of typical user-mode x86, with explicit
//! dual-mode descriptions: every entry that touches a register or a
//! flag spells out **both** the 32-bit form (ESP / EIP / EFLAGS) and
//! the 64-bit form (RSP / RIP / RFLAGS). Lookups are
//! case-insensitive zero-allocation linear scans against `MNEMONICS`
//! (126 entries × `eq_ignore_ascii_case`) — under a microsecond, fires
//! only on hover, no caching needed.
//!
//! Pairs with [`crate::idiom`] for multi-instruction
//! pattern detection (prologue / epilogue / NULL-check / call-with-args /
//! get-IP idiom / etc.) and [`crate::abi`] for calling-
//! convention argument hints.
//!
//! SSE/AVX/x87 floating-point opcodes are deliberately omitted; this
//! is meant for general-purpose code reverse engineering, not
//! numerical kernels.

use crate::i18n::Locale;

/// High-level grouping. Surfaced via `Category` only — the renderer
/// doesn't switch tints on category yet but a future
/// "color by category" mode hooks straight into this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Category {
    DataMove,
    Arithmetic,
    Logic,
    Compare,
    BitOp,
    ControlFlow,
    Stack,
    String,
    System,
    ConditionalMove,
    Misc,
}

/// One catalogue entry. `en`/`ru` are the Standard-tier
/// descriptions shown in the tooltip; `gotcha_en`/`gotcha_ru` are
/// optional warnings about common anti-RE / anti-debug / obfuscation
/// patterns that abuse this mnemonic. `description_tiers` /
/// `gotcha_tiers` ride alongside as the verbosity-aware extensions:
/// empty tier strings fall back to the Standard `en`/`ru` pair via
/// [`super::hint_verbosity::pick`]. `category` groups entries for
/// future styling.
#[derive(Debug, Clone, Copy)]
pub struct MnemonicInfo {
    /// High-level grouping — see [`Category`].
    pub category: Category,
    /// English description (Standard tier, one line, ≤ ~240 chars).
    pub en: &'static str,
    /// Russian description (Standard tier).
    pub ru: &'static str,
    /// Optional anti-RE / anti-debug / obfuscation warning,
    /// English (Standard tier).
    pub gotcha_en: Option<&'static str>,
    /// Optional anti-RE / anti-debug / obfuscation warning,
    /// Russian (Standard tier).
    pub gotcha_ru: Option<&'static str>,
    /// Compact / Educational tier strings for the **description**.
    /// `HintTiers::EMPTY` falls back to `en`/`ru`.
    pub description_tiers: super::HintTiers,
    /// Compact / Educational tier strings for the **gotcha** line.
    /// `HintTiers::EMPTY` falls back to `gotcha_en`/`gotcha_ru` (or
    /// `None` for entries that have no gotcha at all).
    pub gotcha_tiers: super::HintTiers,
}

impl MnemonicInfo {
    /// Helper: locale-appropriate Standard-tier description. Stable
    /// shim for downstream callers that haven't adopted
    /// [`Self::description_for`].
    #[inline]
    #[must_use]
    pub fn description(&self, locale: Locale) -> &'static str {
        match locale {
            Locale::En => self.en,
            Locale::Ru => self.ru,
        }
    }

    /// Locale + verbosity-aware description with fallback to
    /// `Standard` for unauthored Compact / Educational tiers.
    #[inline]
    #[must_use]
    pub fn description_for(&self, locale: Locale, verbosity: super::HintVerbosity) -> &'static str {
        super::hint_verbosity::pick(&self.description_tiers, self.en, self.ru, locale, verbosity)
    }

    /// Helper: locale-appropriate Standard-tier gotcha (or `None`).
    /// Stable shim.
    #[inline]
    #[must_use]
    pub fn gotcha(&self, locale: Locale) -> Option<&'static str> {
        match locale {
            Locale::En => self.gotcha_en,
            Locale::Ru => self.gotcha_ru,
        }
    }

    /// Locale + verbosity-aware gotcha. Returns `None` when the
    /// entry has no gotcha **for the requested locale**; otherwise
    /// picks the tier with fallback. Locale-first matching (not
    /// both-or-neither extraction) means asymmetric entries —
    /// `gotcha_en: Some(_)`, `gotcha_ru: None` — still surface
    /// the EN warning to an EN-locale caller instead of silently
    /// dropping it. The tier-string is wrapped in `Some` so the
    /// call-site `Option`-flow stays identical to [`Self::gotcha`].
    #[inline]
    #[must_use]
    pub fn gotcha_for(
        &self,
        locale: Locale,
        verbosity: super::HintVerbosity,
    ) -> Option<&'static str> {
        let standard = match locale {
            Locale::En => self.gotcha_en?,
            Locale::Ru => self.gotcha_ru?,
        };
        // Build a single-locale fallback shim so `pick`'s usual
        // shape works even when only one locale has standard text.
        Some(super::hint_verbosity::pick(
            &self.gotcha_tiers,
            self.gotcha_en.unwrap_or(standard),
            self.gotcha_ru.unwrap_or(standard),
            locale,
            verbosity,
        ))
    }
}

/// Look up the catalogue entry for a mnemonic.
///
/// Case-insensitive and zero-allocation; trims surrounding whitespace
/// before matching so callers can pass the raw `instr.mnemonic()`
/// string straight in.
#[must_use]
pub fn lookup(mnemonic: &str) -> Option<&'static MnemonicInfo> {
    let needle = mnemonic.trim();
    if needle.is_empty() {
        return None;
    }
    MNEMONICS
        .iter()
        .find(|(name, _)| needle.eq_ignore_ascii_case(name))
        .map(|(_, info)| info)
}

/// Return the locale-appropriate description for `mnemonic`, or `None`
/// when the mnemonic is unknown / outside the curated catalogue.
#[must_use]
pub fn explain(mnemonic: &str, locale: Locale) -> Option<&'static str> {
    lookup(mnemonic).map(|info| info.description(locale))
}

/// Return the locale-appropriate gotcha for `mnemonic`, or `None`
/// when the mnemonic is unknown OR has no documented gotcha.
#[must_use]
pub fn gotcha(mnemonic: &str, locale: Locale) -> Option<&'static str> {
    lookup(mnemonic).and_then(|info| info.gotcha(locale))
}

// Builder helpers keep the catalogue table compact + readable.
//
// `entry` / `entry_g` produce Standard-tier only entries — currently
// **unused** because every catalogue entry has been upgraded to
// `entry_t` / `entry_gt` with authored Compact / Educational tiers.
// They stay as scaffolding for future minimal additions: a contributor
// adding a stub entry can call `entry(...)` and rely on the renderer's
// fallback to `en`/`ru` until tiers are authored. The
// `#[allow(dead_code)]` is required while no caller exists; remove
// when the first call site appears.
#[allow(dead_code)] // scaffolding builder for Standard-only entries — see block comment above
const fn entry(category: Category, en: &'static str, ru: &'static str) -> MnemonicInfo {
    MnemonicInfo {
        category,
        en,
        ru,
        gotcha_en: None,
        gotcha_ru: None,
        description_tiers: super::HintTiers::EMPTY,
        gotcha_tiers: super::HintTiers::EMPTY,
    }
}

/// Standard-tier entry with explicitly authored Compact + Educational
/// description tiers. Gotcha stays empty.
const fn entry_t(
    category: Category,
    en: &'static str,
    ru: &'static str,
    description_tiers: super::HintTiers,
) -> MnemonicInfo {
    MnemonicInfo {
        category,
        en,
        ru,
        gotcha_en: None,
        gotcha_ru: None,
        description_tiers,
        gotcha_tiers: super::HintTiers::EMPTY,
    }
}

/// Standard-tier entry with gotcha + authored Compact + Educational
/// tier strings for both description and gotcha.
const fn entry_gt(
    category: Category,
    en: &'static str,
    ru: &'static str,
    gotcha_en: &'static str,
    gotcha_ru: &'static str,
    description_tiers: super::HintTiers,
    gotcha_tiers: super::HintTiers,
) -> MnemonicInfo {
    MnemonicInfo {
        category,
        en,
        ru,
        gotcha_en: Some(gotcha_en),
        gotcha_ru: Some(gotcha_ru),
        description_tiers,
        gotcha_tiers,
    }
}

#[allow(dead_code)] // scaffolding builder for Standard-only entries with gotcha — see `entry` comment
const fn entry_g(
    category: Category,
    en: &'static str,
    ru: &'static str,
    gotcha_en: &'static str,
    gotcha_ru: &'static str,
) -> MnemonicInfo {
    MnemonicInfo {
        category,
        en,
        ru,
        gotcha_en: Some(gotcha_en),
        gotcha_ru: Some(gotcha_ru),
        description_tiers: super::HintTiers::EMPTY,
        gotcha_tiers: super::HintTiers::EMPTY,
    }
}

// ── Catalogue ────────────────────────────────────────────────────────────────

const MNEMONICS: &[(&str, MnemonicInfo)] = &[
    // ── Data movement ────────────────────────────────────────────────────
    (
        "mov",
        entry_gt(
            Category::DataMove,
            "Copy source → destination. Flags untouched. 32/64-bit forms differ only in operand size (E.. vs R.. registers, dword vs qword memory).",
            "Скопировать источник → приёмник. Флаги не меняются. 32/64-битные формы отличаются только размером операнда (E.. vs R.. регистры, dword vs qword память).",
            "VMProtect / Themida heavily abuse `mov` for register juggling — long chains `mov r1,r2; mov r2,r3; …` often boil down to a single original move under the obfuscation.",
            "VMProtect / Themida активно используют `mov` для перетасовки регистров — длинные цепочки `mov r1,r2; mov r2,r3; …` часто сводятся к одному реальному переносу.",
            super::HintTiers {
                compact_en: "Copy src→dst; flags unchanged; operand size set by register width.",
                compact_ru: "Скопировать src→dst; флаги не меняются; размер — по ширине регистра.",
                educational_en: "\
`mov dst, src` copies the value of `src` into `dst` without reading or writing memory beyond the \
explicit operand, and leaves all flags (CF/ZF/SF/OF/PF/AF) completely unmodified. \
In 32-bit mode the register form is `mov eax, ebx` (4-byte write zeros the upper 32 bits in x64 \
by the implicit zero-extension rule); in 64-bit mode `mov rax, rbx` copies 8 bytes. \
Encoding variants include the compact `B8+rd` form for loading an immediate into a register, \
the `C7 /0` form for memory destinations, and the REX.W-prefixed 64-bit forms (e.g. `REX.W B8`). \
At the C/Rust source level, any simple assignment (`x = y;`, `let x = y;`) or pointer copy \
compiles to `mov`; return values land in `eax`/`rax` via `mov` before `ret`.",
                educational_ru: "\
`mov dst, src` копирует значение `src` в `dst`, не обращаясь к памяти за пределами явного \
операнда, и не меняет ни одного флага (CF/ZF/SF/OF/PF/AF). \
В 32-битном режиме `mov eax, ebx` (4-байтная запись в x64 обнуляет старшие 32 бита \
благодаря неявному zero-extension); в 64-битном — `mov rax, rbx` копирует 8 байт. \
Среди кодировок: компактная `B8+rd` для загрузки константы в регистр, `C7 /0` для памяти, \
REX.W-формы для 64-битных операндов. \
На уровне C/Rust любое простое присваивание (`x = y;`, `let x = y;`) или копирование \
указателя компилируется в `mov`; возвращаемое значение помещается в `eax`/`rax` через `mov` \
перед `ret`.",
            },
            super::HintTiers {
                compact_en: "VMProtect chains mov-shuffles that collapse to one real move.",
                compact_ru: "VMProtect цепляет mov-перестановки, сворачивающиеся в одну реальную.",
                educational_en: "\
VMProtect and Themida virtualise hot functions by replacing native instructions with a sequence of \
`mov` register-shuffles and memory loads/stores that model a custom stack machine. \
When data-flow-analysing such a region, many `mov r1,r2; mov r2,r3` chains compose to a single \
identity or rename — collapsing them (e.g. via SSA or symbolic execution) dramatically reduces \
the apparent complexity. \
A second abuse pattern is using `mov` to a memory-mapped I/O location as a covert channel: \
writing to a known hypervisor port hides control flow from a static analyser that treats all \
memory writes as side-effect-free.",
                educational_ru: "\
VMProtect и Themida виртуализируют горячие функции, заменяя нативные инструкции \
последовательностями `mov`-перемешиваний и обращений к памяти, моделирующих кастомную \
стек-машину. \
При анализе потока данных в таком регионе цепочки `mov r1,r2; mov r2,r3` часто сворачиваются \
в единственное переименование — их коллапс (через SSA или символьное исполнение) резко снижает \
кажущуюся сложность. \
Второй паттерн злоупотребления — `mov` в memory-mapped I/O как скрытый канал: запись в \
известный порт гипервизора прячет поток управления от статического анализатора, \
считающего все записи в память побочно-эффектными.",
            },
        ),
    ),
    (
        "lea",
        entry_gt(
            Category::DataMove,
            "Load Effective Address — compute the address expression and write it to the register; no memory is read. 32-bit form uses E.., 64-bit uses R.. or RIP-relative.",
            "Вычислить эффективный адрес и записать его в регистр; память НЕ читается. 32-битная форма — E.., 64-битная — R.. или RIP-relative.",
            "Common obfuscation: `lea reg, [reg+const]` is a flag-free `add reg, const`. Look for `lea eax, [eax+1]` instead of `inc eax`, `lea reg, [reg*2+0]` for shifts, etc.",
            "Типичная обфускация: `lea reg, [reg+const]` — это `add reg, const` без изменения флагов. Ищите `lea eax, [eax+1]` вместо `inc eax`, `lea reg, [reg*2+0]` вместо сдвигов.",
            super::HintTiers {
                compact_en: "Compute address expr → reg; no memory access; flags untouched.",
                compact_ru: "Вычислить адрес → регистр; без чтения памяти и без флагов.",
                educational_en: "\
`lea reg, [base + index*scale + disp]` evaluates the SIB+displacement address formula using the \
ALU and stores the result in `reg` — no memory dereference ever occurs. \
This makes it a multi-purpose arithmetic instruction: `lea eax, [eax + 4]` adds 4 \
(flag-free), `lea eax, [eax + eax]` doubles, `lea eax, [eax*4 + 0]` shifts left by 2. \
In x64, RIP-relative encoding (`lea rax, [rip + offset]`) is how the linker resolves \
global symbol addresses in PIC/PIE code and how Rust statics are accessed. \
Compilers prefer `lea` over `add`/`imul` when the scale factor matches and they want to \
preserve flags for a subsequent `Jcc`.",
                educational_ru: "\
`lea reg, [base + index*scale + disp]` вычисляет адресную формулу SIB+смещение на ALU \
и записывает результат в `reg` — обращения к памяти не происходит. \
Это делает инструкцию универсальным арифметическим инструментом: `lea eax, [eax + 4]` — \
сложение без флагов, `lea eax, [eax + eax]` — удвоение, `lea eax, [eax*4 + 0]` — сдвиг на 2. \
В x64 RIP-relative кодировка (`lea rax, [rip + offset]`) — это способ, которым линковщик \
разрешает адреса глобальных символов в PIC/PIE-коде и Rust-статиках. \
Компиляторы предпочитают `lea` вместо `add`/`imul`, когда масштаб совпадает и нужно \
сохранить флаги для последующего `Jcc`.",
            },
            super::HintTiers {
                compact_en: "`lea reg,[reg+c]` is flag-free add; watch for arithmetic disguised as address calc.",
                compact_ru: "`lea reg,[reg+c]` — сложение без флагов; ищите арифметику под видом адресации.",
                educational_en: "\
Obfuscators exploit the fact that `lea` does not touch flags to perform arithmetic \
inside loops where the surrounding `cmp`/`Jcc` must see unmodified flags. \
Patterns like `lea eax, [eax+1]` (increment), `lea eax, [eax*2]` (double), \
and `lea eax, [ecx*8 + edx]` (scaled multiply-add) are mechanically equivalent to \
`inc`, `shl`, and `imul`/`add` but defeat simple mnemonic-based signatures. \
When tracing a complex computation, apply symbolic substitution: replace the `lea` \
with the arithmetic expression its SIB encoding encodes, then simplify.",
                educational_ru: "\
Обфускаторы эксплуатируют тот факт, что `lea` не трогает флаги, выполняя арифметику \
внутри циклов там, где окружающий `cmp`/`Jcc` должен видеть нетронутые флаги. \
Паттерны `lea eax, [eax+1]` (инкремент), `lea eax, [eax*2]` (удвоение), \
`lea eax, [ecx*8 + edx]` (масштабируемое multiply-add) механически эквивалентны \
`inc`, `shl`, `imul`/`add`, но обходят простые сигнатуры по мнемонике. \
При трассировке сложного вычисления применяйте символьную подстановку: заменяйте \
`lea` арифметическим выражением, закодированным в его SIB, и упрощайте.",
            },
        ),
    ),
    (
        "xchg",
        entry_gt(
            Category::DataMove,
            "Atomic swap of two operands (the `lock` prefix is implicit on memory operands). Works identically in x32 and x64 modulo register width.",
            "Атомарный обмен двух операндов (префикс `lock` неявен для памяти). В x32 и x64 работает одинаково с поправкой на ширину регистров.",
            "`xchg reg, reg` to itself is a 1-byte `nop` (0x90 = `xchg eax/rax, eax/rax`). Mutation engines love filler `xchg` chains that cancel out.",
            "`xchg reg, reg` сам с собой — это 1-байтный `nop` (0x90 = `xchg eax/rax, eax/rax`). Мутационные движки любят заполнять код парными `xchg`, которые гасят друг друга.",
            super::HintTiers {
                compact_en: "Atomic swap; memory operand implies LOCK; 0x90 = xchg eax,eax = nop.",
                compact_ru: "Атомарный обмен; операнд-память → неявный LOCK; 0x90 = xchg eax,eax = nop.",
                educational_en: "\
`xchg dst, src` swaps the contents of `dst` and `src` atomically: when either operand is \
a memory location, the CPU asserts the bus-lock signal for the duration (equivalent to \
`lock xchg`) — this is the one x86 instruction where the LOCK semantic is unconditional. \
The canonical spinlock implementation in C11/C++11 atomics (`atomic_exchange`) compiles \
to `xchg [mem], reg` on x86. \
The byte 0x90 is the short encoding of `xchg eax, eax` (in x64: `xchg rax, rax`), which \
has been the architecturally-defined `nop` since the 8086; REX-prefixed 0x90 variants \
behave differently and are not true nops. \
Flags are completely unaffected by `xchg`.",
                educational_ru: "\
`xchg dst, src` атомарно меняет содержимое `dst` и `src` местами: если один из операндов — \
память, CPU удерживает сигнал блокировки шины на всё время (эквивалент `lock xchg`) — \
это единственная инструкция x86, где семантика LOCK безусловна. \
Каноническая реализация спинлока в C11/C++11 (`atomic_exchange`) компилируется в \
`xchg [mem], reg` на x86. \
Байт 0x90 — короткая кодировка `xchg eax, eax` (в x64: `xchg rax, rax`), \
которая является архитектурно определённым `nop` с эпохи 8086; REX-prefixed варианты \
0x90 ведут себя иначе и не являются настоящими nop. \
Флаги `xchg` не меняет.",
            },
            super::HintTiers {
                compact_en: "Paired xchg chains cancel — mutation engine NOP filler.",
                compact_ru: "Парные xchg гасят друг друга — заполнитель NOP мутационного движка.",
                educational_en: "\
Mutation engines generate paired `xchg r1, r2; xchg r1, r2` sequences because each pair \
is a net no-op yet uses different bytes than 0x90, defeating simple NOP-sled detection. \
Extended chains `xchg r1,r2; xchg r2,r3; xchg r1,r2` compose to a permutation of \
registers — track the live-variable state across them to find the net effect. \
Because `xchg` with a memory operand carries an implicit LOCK, inserting many such \
instructions also artificially inflates the measured execution time, making timing-based \
anti-debug detectors fire in analysis environments.",
                educational_ru: "\
Мутационные движки генерируют парные `xchg r1, r2; xchg r1, r2`, потому что каждая пара — \
net no-op, но использует байты, отличные от 0x90, обходя детектирование NOP-sled. \
Расширенные цепочки `xchg r1,r2; xchg r2,r3; xchg r1,r2` составляют перестановку \
регистров — отслеживайте состояние живых переменных по всей цепочке, чтобы найти \
суммарный эффект. \
Так как `xchg` с операндом-памятью несёт неявный LOCK, вставка множества таких \
инструкций также искусственно завышает измеренное время выполнения, заставляя срабатывать \
анти-debug детекторы, основанные на тайминге.",
            },
        ),
    ),
    (
        "movsx",
        entry_t(
            Category::DataMove,
            "Move with sign-extension — copy and replicate the top bit so a smaller signed value keeps its sign in the wider register. Works for byte→word/dword and word→dword in x32; adds byte/word/dword→qword in x64.",
            "Перенос со знаковым расширением — старший бит дублируется, знак сохраняется. byte→word/dword и word→dword в x32; в x64 добавляется byte/word/dword→qword.",
            super::HintTiers {
                compact_en: "Sign-extend r/m → larger reg; replicates top bit.",
                compact_ru: "Знаковое расширение r/m в больший рег; дублирует старший бит.",
                educational_en: "\
`movsx dst, src` reads a narrow source (8- or 16-bit in x32; 8-, 16-, or 32-bit in x64) \
and writes a wider destination by replicating the source's most-significant bit into all \
added upper bits — identical to the hardware sign-extension a C cast performs on `int8_t` → \
`int32_t`. \
The instruction does NOT touch CF, OF, ZF, SF, or PF; flags are fully preserved. \
In x64 code, compilers emit `movsx rax, [mem8]` or `movsx eax, [mem16]` after signed \
byte/word loads; contrast `movzx` (zero-fill, unsigned widening). \
`movsxd` is the x64-only variant that handles the 32→64 case; in x32 there is no dedicated \
dword→qword widening because 64-bit registers do not exist.",
                educational_ru: "\
`movsx dst, src` читает узкий источник (8 или 16 бит в x32; 8, 16 или 32 бит в x64) \
и записывает в более широкий приёмник, распространяя старший бит источника на все \
добавленные старшие биты — то же самое делает C при приведении `int8_t` → `int32_t`. \
Флаги CF, OF, ZF, SF, PF не изменяются. \
В x64 компилятор выдаёт `movsx rax, [mem8]` или `movsx eax, [mem16]` для знаковых загрузок; \
`movzx` — аналог для беззнакового расширения (заполнение нулями). \
`movsxd` — x64-вариант для случая 32→64; в x32 такой инструкции нет, так как 64-битных \
регистров не существует.",
            },
        ),
    ),
    (
        "movsxd",
        entry_t(
            Category::DataMove,
            "Sign-extend a 32-bit value into a 64-bit register. **x64-only** — the 32-bit instruction set doesn't have it. Common after a 32-bit array index in 64-bit code.",
            "Знаковое расширение 32-битного значения в 64-битный регистр. **Только x64** — в 32-битном наборе её нет. Часто после 32-битного индекса массива в x64-коде.",
            super::HintTiers {
                compact_en: "Sign-extend 32-bit r/m → 64-bit reg (x64 only).",
                compact_ru: "Знаковое расширение 32-битного r/m → 64-битный рег (только x64).",
                educational_en: "\
`movsxd r64, r/m32` replicates bit 31 of the source into bits 63–32 of the destination — \
the x64 equivalent of `movsx` for the 32→64 widening case. \
It is x64-exclusive; the 32-bit ISA has no dedicated dword→qword widening because \
64-bit registers do not exist there. \
Compilers generate `movsxd` when a 32-bit signed integer (C `int`) is used as a 64-bit \
pointer offset: `movsxd rax, ecx` followed by `mov rax, [rbx + rax*8]`. \
Contrast `mov eax, r/m32` which zero-extends implicitly (upper 32 bits cleared) and is \
preferred for unsigned indices — `movsxd` is only necessary when the index can be negative.",
                educational_ru: "\
`movsxd r64, r/m32` распространяет бит 31 источника на биты 63–32 приёмника — \
x64-аналог `movsx` для расширения 32→64. \
Инструкция существует только в x64; в 32-битном ISA 64-битных регистров нет. \
Компилятор генерирует `movsxd`, когда 32-битное знаковое целое (C `int`) \
используется как смещение 64-битного указателя: `movsxd rax, ecx` + `mov rax, [rbx + rax*8]`. \
Для беззнакового индекса предпочтительнее `mov eax, r/m32`, который неявно обнуляет \
старшие 32 бита; `movsxd` нужен только если индекс может быть отрицательным.",
            },
        ),
    ),
    (
        "movzx",
        entry_t(
            Category::DataMove,
            "Move with zero-extension — copy and clear the upper bits. Used for unsigned widening; works the same in x32 and x64.",
            "Перенос с нулевым расширением — старшие биты обнуляются. Беззнаковое расширение, одинаково в x32 и x64.",
            super::HintTiers {
                compact_en: "Zero-extend r/m8/16 → wider reg; clears upper bits.",
                compact_ru: "Нулевое расширение r/m8/16 → больший рег; обнуляет старшие биты.",
                educational_en: "\
`movzx dst, src` reads an 8- or 16-bit source and writes it into a wider register with \
all upper bits cleared to zero — the unsigned-widening counterpart to `movsx`. \
No arithmetic flags are modified. \
In x64 code, loading a byte or word from memory with `movzx` is preferable to a plain \
`mov al, [mem]` + narrowing because the latter leaves the upper bits of `rax` stale, \
whereas `movzx eax, byte [mem]` implicitly clears bits 32–63 of `rax` as a side effect \
of writing a 32-bit result. \
A common compiler pattern is `movzx eax, byte [rbp-4]` to load a `uint8_t` local into \
a full register for subsequent arithmetic without a masking `and`.",
                educational_ru: "\
`movzx dst, src` читает 8- или 16-битный источник и записывает его в более широкий \
регистр, обнуляя все старшие биты — беззнаковый аналог `movsx`. \
Флаги не меняются. \
В x64 `movzx eax, byte [mem]` предпочтительнее `mov al, [mem]` + арифметика: \
запись в 32-битный регистр неявно обнуляет биты 32–63 `rax`, \
тогда как запись в `al` оставляет старшие биты стale. \
Типичный паттерн компилятора: `movzx eax, byte [rbp-4]` для загрузки `uint8_t` \
в полный регистр без последующего `and eax, 0xFF`.",
            },
        ),
    ),
    (
        "push",
        entry_gt(
            Category::Stack,
            "Push onto the stack. **x32**: ESP -= 4, [ESP] = src. **x64**: RSP -= 8, [RSP] = src. Operand size locked to the mode (no `push eax` in x64 — only `push rax`).",
            "Положить в стек. **x32**: ESP -= 4, [ESP] = src. **x64**: RSP -= 8, [RSP] = src. Размер операнда привязан к режиму (в x64 нет `push eax` — только `push rax`).",
            "ROP gadget building block. `push reg; ret` is a manual jump that bypasses CFG / RFG mitigations — see it in exploits and rare in normal code.",
            "Кирпичик для ROP-цепочек. `push reg; ret` — ручной переход, обходит CFG/RFG-защиту — встречается в эксплоитах, в обычном коде почти не бывает.",
            super::HintTiers {
                compact_en: "Decrement SP then write src to [SP]; size fixed to mode (4 or 8 bytes).",
                compact_ru: "Уменьшить SP, записать src в [SP]; размер фиксирован режимом (4 или 8 байт).",
                educational_en: "\
`push src` atomically decrements the stack pointer and writes `src` to the new top-of-stack. \
In **x32** mode: `ESP -= 4; [ESP] = src` (4-byte write). \
In **x64** mode: `RSP -= 8; [RSP] = src` (8-byte write). \
There is no `push eax` encoding in 64-bit mode — the 32-bit register forms were removed; \
only 64-bit register or sign-extended 8/32-bit immediate forms exist (REX.W is implicit). \
Function prologues use `push rbp` to save the frame pointer; calling conventions pass \
extra arguments via `push` in x32 cdecl/stdcall (x64 uses registers for the first 4/6 args). \
An 8-bit immediate `push byte imm8` is sign-extended to 64 bits before being stored.",
                educational_ru: "\
`push src` атомарно уменьшает указатель стека и записывает `src` на новую вершину стека. \
В режиме **x32**: `ESP -= 4; [ESP] = src` (4-байтная запись). \
В режиме **x64**: `RSP -= 8; [RSP] = src` (8-байтная запись). \
В 64-битном режиме нет кодировки `push eax` — формы 32-битных регистров убраны; \
есть только 64-битные регистры или знаково-расширенные 8/32-битные иммедиаты (REX.W неявен). \
Пролог функции использует `push rbp` для сохранения указателя фрейма; соглашения о \
вызовах передают лишние аргументы через `push` в x32 cdecl/stdcall (в x64 первые 4/6 — \
через регистры). \
8-битный иммедиат `push byte imm8` знаково расширяется до 64 бит перед сохранением.",
            },
            super::HintTiers {
                compact_en: "`push reg; ret` = manual jump, bypasses CFG — ROP gadget core.",
                compact_ru: "`push reg; ret` = ручной переход, обходит CFG — основа ROP-гаджета.",
                educational_en: "\
In Return-Oriented Programming the attacker chains gadgets that end in `ret`; a `push reg; ret` \
sequence redirects control to the value in `reg` without using `jmp` or `call`, evading \
Control Flow Guard (CFG) and Intel CET's shadow stack checks when those defences cover only \
direct/indirect-call targets. \
Legitimate code almost never places a bare `push reg` immediately before `ret` at the same \
nesting level — it signals either hand-written asm trampolines or exploit payloads. \
In non-exploit contexts, sequences of `push` with mismatched `pop` counts indicate stack \
pivoting or deliberate frame-pointer clobbering for anti-unwind protection.",
                educational_ru: "\
В Return-Oriented Programming атакующий цепочкой гаджетов, заканчивающихся `ret`; \
последовательность `push reg; ret` перенаправляет управление на значение в `reg` без \
`jmp` или `call`, обходя Control Flow Guard (CFG) и проверки теневого стека Intel CET, \
когда эти защиты покрывают только цели прямых/косвенных вызовов. \
В легитимном коде голый `push reg` непосредственно перед `ret` на том же уровне \
вложенности почти никогда не встречается — это сигнализирует о ручных asm-трамплинах \
или exploit-пейлоадах. \
Последовательности `push` с несбалансированными `pop` указывают на stack pivoting или \
намеренное уничтожение frame pointer для защиты от раскрутки стека.",
            },
        ),
    ),
    (
        "pop",
        entry_t(
            Category::Stack,
            "Pop from the stack. **x32**: dst = [ESP], ESP += 4. **x64**: dst = [RSP], RSP += 8. Pair to `push`.",
            "Снять со стека. **x32**: dst = [ESP], ESP += 4. **x64**: dst = [RSP], RSP += 8. Парная к `push`.",
            super::HintTiers {
                compact_en: "Read [SP] → dst then increment SP; 4 bytes x32, 8 bytes x64.",
                compact_ru: "Прочитать [SP] → dst, затем увеличить SP; 4 байта x32, 8 байт x64.",
                educational_en: "\
`pop dst` reads the value at the current top-of-stack into `dst`, then increments the stack \
pointer. In **x32**: `dst = [ESP]; ESP += 4`. In **x64**: `dst = [RSP]; RSP += 8`. \
`pop` is the symmetrical counterpart to `push` and is used in function epilogues to restore \
callee-saved registers (e.g. `pop rbp; pop rbx; ret`). \
`pop rsp` is legal and updates RSP from the stack word it just read — used in exploit \
pivots and occasionally in hand-written calling stubs. \
Flags are not modified. The register form has a short 1-byte opcode (0x58+rd in 32-bit; \
same base bytes survive in 64-bit with REX when needed).",
                educational_ru: "\
`pop dst` читает значение с текущей вершины стека в `dst`, затем увеличивает указатель стека. \
В **x32**: `dst = [ESP]; ESP += 4`. В **x64**: `dst = [RSP]; RSP += 8`. \
`pop` — симметричная пара к `push`, используется в эпилогах функций для восстановления \
callee-saved регистров (например, `pop rbp; pop rbx; ret`). \
`pop rsp` легален и обновляет RSP из только что прочитанного слова стека — применяется \
в exploit-pivot'ах и иногда в ручных calling-stub'ах. \
Флаги не меняются. Регистровая форма имеет короткий 1-байтный опкод (0x58+rd в 32-бит; \
те же базовые байты сохраняются в 64-бит с REX при необходимости).",
            },
        ),
    ),
    (
        "pushf",
        entry_gt(
            Category::Stack,
            "Push EFLAGS (16 or 32 bits). The 64-bit form is `pushfq` — the assembler picks based on operand-size prefix.",
            "Положить EFLAGS в стек (16 или 32 бита). 64-битная форма — `pushfq`; ассемблер выбирает по префиксу размера операнда.",
            "Anti-debug: `pushf; pop reg; test reg, 0x100` reads the Trap Flag (TF). If TF=1 a single-step debugger is attached.",
            "Анти-debug: `pushf; pop reg; test reg, 0x100` читает Trap Flag (TF). TF=1 — подключён single-step отладчик.",
            super::HintTiers {
                compact_en: "Push EFLAGS (16/32-bit); use `pushfq` for full 64-bit RFLAGS.",
                compact_ru: "Поместить EFLAGS (16/32 бита) в стек; `pushfq` — полный 64-бит.",
                educational_en: "\
`pushf` decrements SP by 2 (16-bit) or 4 (32-bit) and writes the lower 16 or 32 bits of \
EFLAGS to the new stack top. The x64 form is `pushfq`, which writes all 64 bits of RFLAGS. \
EFLAGS contains CF, PF, AF, ZF, SF, TF, IF, DF, OF, IOPL, NT, and (in RFLAGS) RF, VM, \
AC, VIF, VIP, ID. \
Reading EFLAGS via `pushf; pop reg` is the standard technique for detecting single-step \
mode (TF bit 8), CPUID availability (ID bit 21), and the AC alignment check flag.",
                educational_ru: "\
`pushf` уменьшает SP на 2 (16-бит) или 4 (32-бит) и записывает младшие 16 или 32 бита \
EFLAGS на новую вершину стека. Форма x64 — `pushfq`, записывающая все 64 бита RFLAGS. \
EFLAGS содержит CF, PF, AF, ZF, SF, TF, IF, DF, OF, IOPL, NT и (в RFLAGS) RF, VM, \
AC, VIF, VIP, ID. \
Чтение EFLAGS через `pushf; pop reg` — стандартный способ определить режим single-step \
(бит TF=8), поддержку CPUID (бит ID=21) и флаг выравнивания AC.",
            },
            super::HintTiers {
                compact_en: "TF bit 8 in EFLAGS: `pushf; pop reg; test reg, 0x100` detects single-step.",
                compact_ru: "Бит TF=8 в EFLAGS: `pushf; pop reg; test reg, 0x100` — детект single-step.",
                educational_en: "\
The Trap Flag (TF, bit 8 of EFLAGS) is set by a debugger to single-step execution. \
`pushf; pop reg; test reg, 0x100` reads it without changing it; if non-zero, a \
single-step debugger is attached. \
Protectors extend this: `pushf; or dword [esp], 0x100; popf` arms TF deliberately — the \
next instruction raises a #DB exception that the protector's SEH handler catches to \
detect a debugger. This is the classic \"TF-arming\" anti-debug loop.",
                educational_ru: "\
Trap Flag (TF, бит 8 EFLAGS) устанавливается отладчиком для пошагового выполнения. \
`pushf; pop reg; test reg, 0x100` читает его без изменения; ненулевое значение — \
признак single-step отладчика. \
Протекторы идут дальше: `pushf; or dword [esp], 0x100; popf` вручную взводит TF — \
следующая инструкция вызовет #DB, которое обработчик SEH протектора ловит для \
обнаружения отладчика.",
            },
        ),
    ),
    (
        "pushfq",
        entry_gt(
            Category::Stack,
            "Push the full 64-bit RFLAGS register onto the stack (x64-only).",
            "Положить весь 64-битный RFLAGS в стек (только x64).",
            "Same TF-reading anti-debug as `pushf` but with the full 64-bit flags word.",
            "Та же анти-debug проверка TF, что у `pushf`, но с полным 64-битным словом флагов.",
            super::HintTiers {
                compact_en: "Push full 64-bit RFLAGS to stack (x64-only form of pushf).",
                compact_ru: "Поместить полный 64-бит RFLAGS в стек (x64-форма pushf).",
                educational_en: "\
`pushfq` is the x64-only form of `pushf`: it decrements RSP by 8 and writes all 64 bits \
of RFLAGS to the stack. In 64-bit mode the assembler emits `pushfq` by default when you \
write `pushf`; the REX.W prefix is implied. \
The full RFLAGS word includes all EFLAGS bits plus reserved upper bits. \
`pushfq; pop rax` is the standard x64 way to inspect any RFLAGS bit, including TF (bit 8) \
for single-step detection and ID (bit 21) for CPUID availability.",
                educational_ru: "\
`pushfq` — x64-форма `pushf`: уменьшает RSP на 8 и записывает все 64 бита RFLAGS \
в стек. В 64-битном режиме ассемблер генерирует `pushfq` по умолчанию при написании \
`pushf`; префикс REX.W подразумевается. \
Слово RFLAGS включает все биты EFLAGS плюс зарезервированные старшие биты. \
`pushfq; pop rax` — стандартный x64-способ прочитать любой бит RFLAGS, в том числе \
TF (бит 8) для определения single-step и ID (бит 21) для проверки CPUID.",
            },
            super::HintTiers {
                compact_en: "Same TF-read anti-debug as `pushf`; operates on full 64-bit word.",
                compact_ru: "Та же TF-детекция что у `pushf`; работает с полным 64-битным словом.",
                educational_en: "\
The anti-debug technique is identical to `pushf`: read RFLAGS via `pushfq; pop rax; test \
rax, 0x100` to check TF. In x64, `pushfq` is preferred over `pushf` because it preserves \
the full flags register including bits 32-63. \
TF-arming also works: `pushfq; or qword [rsp], 0x100; popfq` arms the Trap Flag in x64.",
                educational_ru: "\
Антиотладочная техника идентична `pushf`: читаем RFLAGS через `pushfq; pop rax; \
test rax, 0x100` для проверки TF. В x64 `pushfq` предпочтительнее `pushf`, поскольку \
сохраняет полный регистр флагов, включая биты 32-63. \
Взвод TF тоже работает: `pushfq; or qword [rsp], 0x100; popfq` устанавливает TF в x64.",
            },
        ),
    ),
    (
        "popf",
        entry_gt(
            Category::Stack,
            "Pop the stack into EFLAGS (16 or 32 bits).",
            "Снять со стека в регистр флагов EFLAGS (16/32-битная форма).",
            "Anti-debug: `or [esp], 0x100; popf` arms the Trap Flag manually — the next instruction raises a single-step exception that the protector handles in its own SEH chain to detect debuggers.",
            "Анти-debug: `or [esp], 0x100; popf` вручную выставляет Trap Flag — следующая инструкция вызовет single-step исключение, которое протектор перехватит в своём SEH, чтобы обнаружить отладчик.",
            super::HintTiers {
                compact_en: "Pop stack into EFLAGS (16/32-bit); `popfq` for full 64-bit RFLAGS.",
                compact_ru: "Снять стек в EFLAGS (16/32 бита); `popfq` — для полного RFLAGS.",
                educational_en: "\
`popf` reads the value at the current stack top and writes it into the lower 16 or 32 bits \
of EFLAGS, then increments SP. In user mode, certain bits are protected: VM and RF cannot \
be set via `popf`; IOPL can only be modified at ring 0. \
`pushf; popf` is a common idiom for saving and restoring flags around a code region that \
would otherwise clobber them. \
Paired with bit-manipulation on the stack word, `popf` is used to arm or clear specific \
flags such as TF, DF, or AC.",
                educational_ru: "\
`popf` читает значение с вершины стека, записывает его в младшие 16 или 32 бита EFLAGS \
и увеличивает SP. В user mode часть битов защищена: VM и RF нельзя установить через \
`popf`; IOPL изменяется только в ring 0. \
`pushf; popf` — типичный паттерн сохранения и восстановления флагов вокруг кода, \
который их затирает. \
В паре с манипуляцией битами слова стека `popf` используется для взвода/сброса \
конкретных флагов: TF, DF или AC.",
            },
            super::HintTiers {
                compact_en: "TF-arming: `or [esp], 0x100; popf` arms single-step to trap a debugger.",
                compact_ru: "Взвод TF: `or [esp], 0x100; popf` — ловушка для отладчика.",
                educational_en: "\
`or [esp], 0x100; popf` sets TF in EFLAGS without triggering a single-step on the `popf` \
itself. The very next instruction will then raise a #DB exception. \
A protector registers its own SEH (x32) or VEH (x64) handler: if its handler receives the \
#DB, no external debugger is present and the protector handles it silently; if an external \
debugger is attached it intercepts the #DB first, revealing itself.",
                educational_ru: "\
`or [esp], 0x100; popf` устанавливает TF в EFLAGS, не вызывая single-step на самой \
инструкции `popf`. Следующая же инструкция вызовет исключение #DB. \
Протектор регистрирует собственный обработчик SEH (x32) или VEH (x64): если его \
обработчик получает #DB — внешнего отладчика нет, и он обрабатывает его незаметно; \
если внешний отладчик перехватит #DB первым — он себя обнаружит.",
            },
        ),
    ),
    (
        "popfq",
        entry_gt(
            Category::Stack,
            "Pop the stack into the full 64-bit RFLAGS register (x64-only).",
            "Снять со стека в полный 64-битный RFLAGS (только x64).",
            "Same TF-arming anti-debug as `popf`.",
            "Та же анти-debug установка TF, что у `popf`.",
            super::HintTiers {
                compact_en: "Pop 8 bytes from stack into full 64-bit RFLAGS (x64-only).",
                compact_ru: "Снять 8 байт со стека в полный 64-бит RFLAGS (только x64).",
                educational_en: "\
`popfq` reads 8 bytes from the stack top into the full 64-bit RFLAGS register, then \
increments RSP by 8. It is the x64 counterpart to `popf`. \
As with `popf`, certain bits cannot be set from user mode (VM, RF), and IOPL modification \
requires ring 0. \
`pushfq; popfq` is the x64 idiom for a complete flags save/restore cycle.",
                educational_ru: "\
`popfq` читает 8 байт с вершины стека в полный 64-битный RFLAGS и увеличивает RSP на 8. \
x64-аналог `popf`. Как и `popf`, в user mode не позволяет установить VM и RF; \
изменение IOPL требует ring 0. \
`pushfq; popfq` — x64-идиома для полного цикла сохранения и восстановления флагов.",
            },
            super::HintTiers {
                compact_en: "Same TF-arming anti-debug as `popf`; operates on full RFLAGS.",
                compact_ru: "Та же TF-ловушка что у `popf`; работает с полным RFLAGS.",
                educational_en: "\
TF-arming in x64: `pushfq; or qword [rsp], 0x100; popfq` sets TF in RFLAGS. The next \
instruction raises #DB. Otherwise identical to the `popf` anti-debug pattern but operates \
on the full 64-bit flags word.",
                educational_ru: "\
Взвод TF в x64: `pushfq; or qword [rsp], 0x100; popfq` устанавливает TF в RFLAGS. \
Следующая инструкция вызовет #DB. В остальном идентично паттерну `popf`, \
но работает с полным 64-битным словом флагов.",
            },
        ),
    ),
    (
        "enter",
        entry_gt(
            Category::Stack,
            "Build a stack frame. **x32**: pushes EBP, sets EBP=ESP, allocates locals. **x64**: same with RBP/RSP. Slow on modern CPUs; compilers prefer `push rbp; mov rbp, rsp; sub rsp, N`.",
            "Построить стек-фрейм. **x32**: push EBP, EBP=ESP, выделение под локальные. **x64**: то же с RBP/RSP. На современных CPU медленнее ручной пары `push rbp; mov rbp, rsp; sub rsp, N` — компиляторы её и предпочитают.",
            "Seeing `enter` in modern code = handwritten asm or a deliberate signature. MSVC / GCC / Clang never emit it.",
            "`enter` в современном коде — рукописный asm или преднамеренная сигнатура. MSVC / GCC / Clang её не генерируют.",
            super::HintTiers {
                compact_en: "Build stack frame; compilers emit `push rbp; mov rbp,rsp; sub rsp,N` instead.",
                compact_ru: "Стек-фрейм; компиляторы предпочитают `push rbp; mov rbp,rsp; sub rsp,N`.",
                educational_en: "\
`enter imm16, imm8` pushes EBP/RBP, sets EBP/RBP = ESP/RSP, and subtracts `imm16` bytes \
from ESP/RSP to allocate local storage. The second operand (lexical nesting level) was \
intended for Pascal nested procedures and is almost always 0. \
On modern CPUs `enter` is a slow microcoded sequence; compilers universally prefer the \
3-instruction prologue `push rbp; mov rbp, rsp; sub rsp, N` which is ~3x faster. \
`enter` in modern compiled output is a strong signal of either hand-written asm or a \
legacy compiler (old Borland/Watcom); protectors may inject it as an anomaly detection \
lure.",
                educational_ru: "\
`enter imm16, imm8` помещает EBP/RBP в стек, устанавливает EBP/RBP = ESP/RSP и \
вычитает `imm16` байт из ESP/RSP для выделения локальных переменных. Второй операнд \
(уровень вложенности для Pascal) почти всегда равен 0. \
На современных CPU `enter` — медленная микрокодированная последовательность; компиляторы \
предпочитают трёхинструкционный пролог `push rbp; mov rbp, rsp; sub rsp, N`, \
который примерно в 3 раза быстрее. \
`enter` в современном скомпилированном коде — признак рукописного asm или устаревшего \
компилятора; протекторы могут внедрять её как аномалию.",
            },
            super::HintTiers {
                compact_en: "`enter` in modern compiled code = handwritten asm; MSVC/GCC/Clang never emit it.",
                compact_ru: "`enter` в современном коде = рукописный asm; MSVC/GCC/Clang не генерируют.",
                educational_en: "\
No modern optimising compiler (MSVC, GCC, Clang, Rust/LLVM) emits `enter` — the \
equivalent `push rbp; mov rbp, rsp; sub rsp, N` prologue is strictly faster on every \
micro-architecture since the Pentium Pro. \
Seeing `enter` in a binary means handwritten asm, a legacy compiler (Borland C++ 3.x, \
Watcom), or deliberate injection by a protector to confuse ABI-aware reverse-engineering \
tools.",
                educational_ru: "\
Ни один современный оптимизирующий компилятор (MSVC, GCC, Clang, Rust/LLVM) не \
генерирует `enter` — эквивалентный пролог `push rbp; mov rbp, rsp; sub rsp, N` \
быстрее на каждой микроархитектуре начиная с Pentium Pro. \
`enter` в бинаре означает рукописный asm, устаревший компилятор (Borland C++ 3.x, \
Watcom) или намеренное внедрение протектором для запутывания ABI-ориентированных \
инструментов реверс-инжиниринга.",
            },
        ),
    ),
    (
        "leave",
        entry_t(
            Category::Stack,
            "Tear down a stack frame. **x32**: ESP=EBP, pop EBP. **x64**: RSP=RBP, pop RBP. Counterpart to `enter`; pairs with `ret` for the standard function epilogue.",
            "Свернуть стек-фрейм. **x32**: ESP=EBP, pop EBP. **x64**: RSP=RBP, pop RBP. Парная к `enter`; вместе с `ret` — стандартный эпилог функции.",
            super::HintTiers {
                compact_en: "Tear down frame: SP=BP then pop BP; pairs with `ret` in epilogue.",
                compact_ru: "Свернуть фрейм: SP=BP, затем pop BP; пара `ret` в эпилоге.",
                educational_en: "\
`leave` collapses the current stack frame in two micro-ops: `mov rsp, rbp` (restore the \
stack pointer, freeing all local storage), then `pop rbp` (restore the caller's frame \
pointer). In **x32**: `ESP = EBP; pop EBP`. In **x64**: `RSP = RBP; pop RBP`. \
It is the counterpart to `enter` but, unlike `enter`, `leave` is routinely emitted by \
GCC, Clang, and MSVC in function epilogues before `ret`. \
A `leave; ret` sequence is the canonical epilogue when frame-pointer omission (`-fomit-\
frame-pointer`) is disabled.",
                educational_ru: "\
`leave` сворачивает стек-фрейм двумя микрооперациями: `mov rsp, rbp` (восстанавливает \
указатель стека, освобождая локальные переменные), затем `pop rbp` (восстанавливает \
frame pointer вызывающего). В **x32**: `ESP = EBP; pop EBP`. В **x64**: `RSP = RBP; pop RBP`. \
Симметрична `enter`, но, в отличие от неё, генерируется GCC, Clang и MSVC в эпилогах \
функций. Пара `leave; ret` — канонический эпилог при отключённом `-fomit-frame-pointer`.",
            },
        ),
    ),
    // ── Arithmetic ───────────────────────────────────────────────────────
    (
        "add",
        entry_t(
            Category::Arithmetic,
            "Integer addition: dest += src. Sets OF/SF/ZF/AF/CF/PF. Operand width follows the mnemonic suffix or register size in x32; same in x64 with R.. registers.",
            "Целочисленное сложение: dest += src. Меняет OF/SF/ZF/AF/CF/PF. Ширина операнда по суффиксу мнемоники или размеру регистра — в x32 и x64 одинаково.",
            super::HintTiers {
                compact_en: "dest += src; sets OF/SF/ZF/AF/CF/PF.",
                compact_ru: "dest += src; меняет OF/SF/ZF/AF/CF/PF.",
                educational_en: "\
`add dst, src` computes `dst = dst + src` and writes the full flag set: CF signals \
unsigned overflow, OF signals signed overflow, ZF is set when result is zero, SF mirrors \
the sign bit, PF reflects low-byte parity, AF tracks half-carry for BCD. \
Encoding variants: `add rax, imm32` sign-extends the 32-bit immediate to 64 bits before \
adding (the `83 /0 ib` short form sign-extends an 8-bit immediate); in x64 all operand \
sizes (8/16/32/64-bit) are available via prefix. \
Common compiler uses: pointer arithmetic (`add rsp, 48` to unwind the stack frame), \
array indexing, and accumulation loops. \
`add reg, reg` doubles a register without the scale-factor constraint of `lea`; \
`add [mem], imm` is the classic unprotected global-counter increment (needs `lock` for SMP).",
                educational_ru: "\
`add dst, src` вычисляет `dst = dst + src` и записывает полный набор флагов: CF — \
беззнаковое переполнение, OF — знаковое, ZF — результат нулевой, SF — бит знака, \
PF — чётность младшего байта, AF — полуперенос для BCD. \
Варианты кодировки: `add rax, imm32` знаково расширяет 32-битный иммедиат до 64 бит перед \
сложением (короткая форма `83 /0 ib` знаково расширяет 8-битный иммедиат); в x64 \
все размеры операндов (8/16/32/64 бит) доступны через префикс. \
Типичные применения компилятором: арифметика указателей (`add rsp, 48` для сворачивания \
стекового фрейма), индексирование массивов, циклы накопления. \
`add reg, reg` удваивает регистр без ограничения на scale-factor, как у `lea`; \
`add [mem], imm` — классическое незащищённое накопление глобального счётчика (для SMP \
нужен `lock`).",
            },
        ),
    ),
    (
        "sub",
        entry_t(
            Category::Arithmetic,
            "Integer subtraction: dest -= src. Sets OF/SF/ZF/AF/CF/PF. Used both for math and to allocate stack space (`sub esp/rsp, N`).",
            "Целочисленное вычитание: dest -= src. Меняет OF/SF/ZF/AF/CF/PF. Используется и для арифметики, и для выделения места на стеке (`sub esp/rsp, N`).",
            super::HintTiers {
                compact_en: "dest -= src; sets OF/SF/ZF/AF/CF/PF; CF=1 on unsigned borrow.",
                compact_ru: "dest -= src; меняет OF/SF/ZF/AF/CF/PF; CF=1 при беззнаковом заёме.",
                educational_en: "\
`sub dst, src` computes `dst = dst - src`, updating all six arithmetic flags. \
CF=1 when the unsigned subtraction borrows (i.e. `dst < src` unsigned); OF=1 when the signed \
result overflows; ZF=1 when result is zero — exactly the flags that `cmp` sets without storing. \
The dominant non-arithmetic use is stack frame allocation: the function prologue emits \
`sub rsp, N` (where N is rounded to a multiple of 16 to maintain ABI alignment) to reserve \
space for local variables and spill slots. \
`sub rsp, 0x28` is the Windows x64 shadow-space allocation seen at the top of nearly every \
Win32 API caller's prologue. \
Same encoding flexibility as `add`: 8-bit sign-extended immediate short form (`83 /5 ib`), \
32-bit immediate (`81 /5 id`), and REX.W-prefixed 64-bit forms.",
                educational_ru: "\
`sub dst, src` вычисляет `dst = dst - src`, обновляя все шесть арифметических флагов. \
CF=1 при беззнаковом заёме (т.е. `dst < src` беззнаково); OF=1 при знаковом переполнении; \
ZF=1 при нулевом результате — именно те флаги, что `cmp` выставляет без записи результата. \
Доминирующее неарифметическое применение — выделение стекового фрейма: пролог функции \
генерирует `sub rsp, N` (N округляется до кратного 16 для соответствия ABI) под локальные \
переменные и spill-слоты. \
`sub rsp, 0x28` — выделение Windows x64 shadow-space, встречающееся в начале пролога \
почти каждого вызывающего Win32 API. \
Та же гибкость кодировок, что у `add`: короткая форма с 8-битным иммедиатом \
(`83 /5 ib`), 32-битная (`81 /5 id`), REX.W-формы для 64 бит.",
            },
        ),
    ),
    (
        "adc",
        entry_t(
            Category::Arithmetic,
            "Add with carry: dest += src + CF. Multi-precision addition primitive (e.g. 128-bit add on x64 = `add lo,lo; adc hi,hi`).",
            "Сложение с переносом: dest += src + CF. Базовая операция для многоразрядной арифметики (128-битное сложение в x64 = `add lo,lo; adc hi,hi`).",
            super::HintTiers {
                compact_en: "dest += src + CF; multi-precision add (128-bit: add lo; adc hi).",
                compact_ru: "dest += src + CF; многоразрядное сложение (128 бит: `add lo; adc hi`).",
                educational_en: "\
`adc dst, src` computes `dst = dst + src + CF`, updating all six arithmetic flags \
(CF, OF, SF, ZF, AF, PF) identically to `add`. \
The primary use is multi-precision addition: to add two 128-bit values on x64, emit \
`add rax, rcx` (low halves, produces carry), then `adc rdx, r8` (high halves, consumes \
that carry). \
On modern out-of-order cores `adc` has the same throughput as `add` (single cycle, \
multiple execution units); the carry dependency is resolved by the rename unit. \
`adc reg, 0` is a compact way to propagate a carry into a register without changing its \
value otherwise — used in big-integer runtime loops. \
Do NOT use `inc` between `add` and `adc` in a carry chain because `inc` preserves CF; \
but `dec` before `adc` also preserves CF, making it safe.",
                educational_ru: "\
`adc dst, src` вычисляет `dst = dst + src + CF`, обновляя все шесть флагов \
(CF, OF, SF, ZF, AF, PF) так же, как `add`. \
Основное применение — многоразрядное сложение: для 128-битных слагаемых в x64: \
`add rax, rcx` (младшие половины, формирует перенос), затем `adc rdx, r8` \
(старшие половины, потребляет перенос). \
На современных OOO-процессорах `adc` имеет ту же пропускную способность, что и `add` \
(один цикл); зависимость по CF разрешает блок переименования. \
`adc reg, 0` — компактный способ протолкнуть перенос в регистр без изменения его значения — \
используется в циклах big-integer.",
            },
        ),
    ),
    (
        "sbb",
        entry_gt(
            Category::Arithmetic,
            "Subtract with borrow: dest -= src + CF. Multi-precision counterpart to `adc`.",
            "Вычитание с заёмом: dest -= src + CF. Парная к `adc` для многоразрядной арифметики.",
            "Branch-free idiom: `sbb eax, eax` produces -1 if CF=1, else 0 — turns a flag into a -1/0 mask without a jump.",
            "Безветвевая идиома: `sbb eax, eax` даёт -1 если CF=1, иначе 0 — превращает флаг в маску -1/0 без перехода.",
            super::HintTiers {
                compact_en: "dest -= src + CF; multi-precision sub; pairs with adc.",
                compact_ru: "dest -= src + CF; многоразрядное вычитание; парная к `adc`.",
                educational_en: "\
`sbb dst, src` computes `dst = dst - src - CF`, updating CF (borrow), OF (signed \
overflow), SF, ZF, AF, and PF. \
It is the subtraction counterpart to `adc`: to subtract two 128-bit values on x64, emit \
`sub rax, rcx` (low halves, produces borrow in CF), then `sbb rdx, r8` (high halves, \
consumes that borrow). \
Like `adc`, `sbb` has single-cycle throughput on modern CPUs; the borrow dependency is \
tracked through the rename unit. \
`sbb reg, 0` propagates borrow without changing the register value otherwise.",
                educational_ru: "\
`sbb dst, src` вычисляет `dst = dst - src - CF`, обновляя CF (заём), OF (знаковое \
переполнение), SF, ZF, AF и PF. \
Это вычитательный аналог `adc`: для вычитания двух 128-битных значений на x64 — \
сначала `sub rax, rcx` (нижние половины, формирует заём в CF), затем `sbb rdx, r8` \
(верхние половины, потребляет этот заём). \
Как и `adc`, `sbb` имеет однотактовую пропускную способность на современных CPU; \
зависимость по заёму отслеживается блоком переименования. \
`sbb reg, 0` пропагирует заём, не меняя значения регистра в остальных случаях.",
            },
            super::HintTiers {
                compact_en: "`sbb eax, eax` → -1 if CF=1, else 0; branchless CF-to-mask.",
                compact_ru: "`sbb eax, eax` → -1 если CF=1, иначе 0; безветвевое CF в маску.",
                educational_en: "\
`sbb eax, eax` subtracts `eax` from itself plus CF: when CF=0 result is 0; when CF=1 \
result is 0-0-1 = -1 (all bits set). \
This idiom converts any carry flag into a -1/0 bitmask without a branch — common in \
compiler-generated branchless code, saturating arithmetic, and obfuscated payloads. \
Pair: `neg reg` sets CF=0 only when `reg` was zero, then `sbb reg, reg` materialises \
a -1/0 mask from that \"is non-zero?\" test.",
                educational_ru: "\
`sbb eax, eax` вычитает `eax` из себя с учётом CF: при CF=0 результат 0; при CF=1 \
результат 0-0-1 = -1 (все биты установлены). \
Эта идиома превращает флаг переноса в маску -1/0 без ветвления — типичная конструкция \
в безветвевом коде компилятора, насыщенной арифметике и обфусцированных нагрузках. \
Пара: `neg reg` выставляет CF=0 только если `reg` был нулём, затем `sbb reg, reg` \
формирует маску -1/0 из этого теста.",
            },
        ),
    ),
    (
        "inc",
        entry_gt(
            Category::Arithmetic,
            "Increment by 1. Sets OF/SF/ZF/AF/PF — but **not** CF (which is what makes it different from `add reg, 1`).",
            "Увеличить на 1. Меняет OF/SF/ZF/AF/PF, но НЕ CF — этим отличается от `add reg, 1`.",
            "x32 has 1-byte `inc reg` opcodes (0x40..0x47) — in x64 those are repurposed as REX prefixes, so `inc eax` becomes a 2-byte form. Tools that misclassify modes show garbage here.",
            "В x32 есть 1-байтные `inc reg` (0x40..0x47) — в x64 эти байты стали REX-префиксами, и `inc eax` кодируется в 2 байта. Инструменты, путающие режимы, показывают мусор.",
            super::HintTiers {
                compact_en: "dest++; sets OF/SF/ZF/AF/PF but NOT CF.",
                compact_ru: "dest++; меняет OF/SF/ZF/AF/PF, но НЕ CF.",
                educational_en: "\
`inc dst` adds 1 to `dst` and updates OF, SF, ZF, AF, and PF — but leaves CF unchanged. \
This CF-preservation is intentional: `inc` is safe inside multi-precision addition loops \
where the carry from an inner `add` must survive across the loop counter increment. \
Using `add reg, 1` instead would clobber CF and break the carry chain. \
In x32 mode, `inc eax`…`inc edi` encode as single bytes 0x40–0x47 (the short form); \
in x64 those byte values became REX prefix bytes, so `inc eax` uses the 2-byte `FF /0` \
form instead. Compilers and obfuscators use `lea eax, [eax+1]` as a flag-free `inc` \
that doesn't modify *any* flag.",
                educational_ru: "\
`inc dst` добавляет 1 к `dst` и обновляет OF, SF, ZF, AF, PF — но оставляет CF нетронутым. \
Это намеренно: `inc` безопасен внутри многоточных циклов сложения, где перенос от \
внутреннего `add` должен сохраняться через шаг инкремента счётчика. \
Использование `add reg, 1` вместо него уничтожает CF и ломает цепочку переносов. \
В режиме x32 `inc eax`…`inc edi` кодируются одним байтом 0x40–0x47 (короткая форма); \
в x64 эти байты стали REX-префиксами, и `inc eax` использует 2-байтную форму `FF /0`. \
Компиляторы и обфускаторы используют `lea eax, [eax+1]` как `inc` без флагов — \
не меняет *ни одного* флага.",
            },
            super::HintTiers {
                compact_en: "0x40–0x47 are REX prefixes in x64; mode confusion shows garbage.",
                compact_ru: "0x40–0x47 — REX-префиксы в x64; путаница режимов — мусор на выходе.",
                educational_en: "\
The byte range 0x40–0x4F was redefined in x64 as the REX prefix family (W/R/X/B extension bits). \
A disassembler that misidentifies a 64-bit code segment as 32-bit will decode these bytes as \
short `inc`/`dec` instructions rather than REX-prefixed 2-byte forms, generating completely \
wrong instruction boundaries and register names downstream. \
Obfuscators deliberately mix 32-bit-look-alike bytes in 64-bit code sections to exploit \
this decoding ambiguity in tools that don't correctly track the current operating mode. \
Always verify the PE/ELF machine field and the CS descriptor to confirm the correct \
decoding mode before trusting the disassembly.",
                educational_ru: "\
Диапазон байт 0x40–0x4F переопределён в x64 как семейство REX-префиксов (биты W/R/X/B). \
Дизассемблер, ошибочно принимающий 64-битный сегмент кода за 32-битный, декодирует эти \
байты как короткие `inc`/`dec`, а не как REX-prefixed 2-байтные формы, генерируя \
полностью неверные границы инструкций и имена регистров далее по тексту. \
Обфускаторы намеренно смешивают байты, похожие на 32-битные, в 64-битных секциях кода, \
чтобы эксплуатировать эту неоднозначность в инструментах, не отслеживающих текущий \
режим работы. \
Всегда проверяйте поле machine в PE/ELF и дескриптор CS, чтобы убедиться в правильном \
режиме декодирования перед тем, как доверять дизассемблированию.",
            },
        ),
    ),
    (
        "dec",
        entry_gt(
            Category::Arithmetic,
            "Decrement by 1. Same flag rules as `inc` (CF preserved).",
            "Уменьшить на 1. Флаги как у `inc` (CF сохраняется).",
            "Same 1-byte (x32) vs REX-prefixed (x64) split as `inc`.",
            "То же раздвоение 1-байт (x32) / REX-префикс (x64), что у `inc`.",
            super::HintTiers {
                compact_en: "dest--; sets OF/SF/ZF/AF/PF but NOT CF.",
                compact_ru: "dest--; меняет OF/SF/ZF/AF/PF, но НЕ CF.",
                educational_en: "\
`dec dst` subtracts 1 from `dst`, updating OF, SF, ZF, AF, PF while preserving CF — \
the symmetric counterpart to `inc`. \
The CF-preservation allows `dec` to be used as a loop counter inside multi-precision \
subtraction loops without disturbing the borrow flag from the preceding `sbb`. \
Reference counting release idioms compile to `dec [ref_count]; je cleanup` — the ZF \
immediately tells whether the count hit zero without a separate `cmp`. \
In x32 mode, `dec eax`…`dec edi` are 1-byte opcodes 0x48–0x4F; in x64 those became the \
upper REX prefix bytes, so `dec eax` encodes as 2 bytes `FF /1`.",
                educational_ru: "\
`dec dst` вычитает 1 из `dst`, обновляя OF, SF, ZF, AF, PF, но сохраняя CF — \
симметричный аналог `inc`. \
Сохранение CF позволяет использовать `dec` как счётчик цикла внутри многоточных \
циклов вычитания, не затрагивая флаг заёма от предшествующего `sbb`. \
Идиомы освобождения счётчика ссылок компилируются в `dec [ref_count]; je cleanup` — \
ZF мгновенно сообщает, достиг ли счётчик нуля, без отдельного `cmp`. \
В режиме x32 `dec eax`…`dec edi` — 1-байтные опкоды 0x48–0x4F; в x64 они стали \
старшими REX-байтами, и `dec eax` кодируется 2 байтами `FF /1`.",
            },
            super::HintTiers {
                compact_en: "0x48–0x4F are REX prefixes in x64; same mode-confusion hazard as inc.",
                compact_ru: "0x48–0x4F — REX-префиксы в x64; та же опасность путаницы режимов, что у inc.",
                educational_en: "\
`dec` shares the x32/x64 opcode-space collision hazard with `inc`: bytes 0x48–0x4F \
are short `dec` in 32-bit mode but upper REX prefixes in 64-bit mode. \
A 64-bit disassembler decoding what it incorrectly believes to be 32-bit code will \
see false `dec` instructions wherever REX.W (0x48) prefixes appear, which is nearly \
every 64-bit memory or arithmetic instruction that touches a 64-bit register. \
The result is a completely garbled instruction stream with wrong boundaries, making \
manual correction necessary.",
                educational_ru: "\
`dec` разделяет с `inc` опасность коллизии опкодов x32/x64: байты 0x48–0x4F — \
короткий `dec` в 32-битном режиме, но старшие REX-префиксы в 64-битном. \
64-битный дизассемблер, ошибочно считающий код 32-битным, будет видеть ложные \
инструкции `dec` везде, где встречаются REX.W-префиксы (0x48), — а это почти каждая \
64-битная арифметическая инструкция или обращение к памяти с 64-битным регистром. \
Результат — полностью искажённый поток инструкций с неверными границами, \
требующий ручного исправления.",
            },
        ),
    ),
    (
        "neg",
        entry_t(
            Category::Arithmetic,
            "Two's complement negation: dest = -dest. CF=0 only when source was zero — so `neg reg; sbb reg, reg` is the classic \"is non-zero?\" → -1/0 mask trick.",
            "Изменить знак (доп. код): dest = -dest. CF=0 только если источник был 0 — так `neg reg; sbb reg, reg` даёт -1/0 маску \"не ноль?\".",
            super::HintTiers {
                compact_en: "Two's-complement negate; CF=0 iff src=0; sets OF/SF/ZF/AF/PF.",
                compact_ru: "Отрицание в доп. коде; CF=0 только при src=0; меняет OF/SF/ZF/AF/PF.",
                educational_en: "\
`neg dst` computes `dst = 0 - dst` (two's complement negation) and updates CF, OF, \
SF, ZF, AF, and PF. \
CF is set to 0 *only* when the source was zero; for any non-zero source CF=1. \
This unique CF behaviour enables the branchless idiom `neg reg; sbb reg, reg`: `neg` \
sets CF based on whether `reg` was non-zero, then `sbb reg, reg` converts CF into a \
-1 (non-zero) or 0 (was zero) mask. \
Negating the minimum signed integer (0x80000000 or 0x8000000000000000) sets OF=1 \
because -INT_MIN is not representable in the same width. \
Note `neg reg` is equivalent to `not reg; inc reg` — compilers sometimes use the two- \
instruction form to avoid flag side-effects of `neg` when the value is already correct.",
                educational_ru: "\
`neg dst` вычисляет `dst = 0 - dst` (отрицание в дополнительном коде), обновляя \
CF, OF, SF, ZF, AF, PF. \
CF равен 0 *только* если источник был нулём; для любого ненулевого источника CF=1. \
Это уникальное поведение CF лежит в основе безветвевой идиомы `neg reg; sbb reg, reg`: \
`neg` устанавливает CF по \"не ноль?\", затем `sbb reg, reg` превращает CF в маску -1/0. \
Отрицание минимального знакового целого (0x80000000) выставляет OF=1, поскольку -INT_MIN \
не представимо в той же разрядности. \
`neg reg` эквивалентно `not reg; inc reg` — компиляторы иногда используют двухинструкционный \
вариант, чтобы избежать побочных эффектов флагов.",
            },
        ),
    ),
    (
        "mul",
        entry_t(
            Category::Arithmetic,
            "Unsigned multiply, implicit operand. **x32**: AL/AX/EAX × src → AX/DX:AX/EDX:EAX. **x64**: adds RAX × src → RDX:RAX. Sets only CF/OF.",
            "Беззнаковое умножение, неявный операнд. **x32**: AL/AX/EAX × src → AX/DX:AX/EDX:EAX. **x64**: добавляет RAX × src → RDX:RAX. Меняет только CF/OF.",
            super::HintTiers {
                compact_en: "Unsigned: rDX:rAX = rAX × src; only CF/OF written.",
                compact_ru: "Беззнаковое: rDX:rAX = rAX × src; меняет только CF/OF.",
                educational_en: "\
`mul src` performs an unsigned multiplication of the *implicit* accumulator by `src`, \
producing a double-width result: \
8-bit: `AL × src → AX`; \
16-bit: `AX × src → DX:AX`; \
32-bit: `EAX × src → EDX:EAX`; \
64-bit (x64 only): `RAX × src → RDX:RAX`. \
Only CF and OF are defined after `mul` (both are set when the upper half of the result \
is non-zero, signalling that the result doesn't fit in the lower half); SF/ZF/PF/AF are \
undefined and must not be relied on. \
Because `mul` always writes the full double-width result, it is used for arbitrary-precision \
arithmetic and cryptographic big-integer routines where the high word carries overflow.",
                educational_ru: "\
`mul src` выполняет беззнаковое умножение *неявного* аккумулятора на `src`, \
давая результат двойной ширины: \
8 бит: `AL × src → AX`; \
16 бит: `AX × src → DX:AX`; \
32 бит: `EAX × src → EDX:EAX`; \
64 бит (только x64): `RAX × src → RDX:RAX`. \
После `mul` определены только CF и OF (оба выставляются, когда старшая половина \
результата ненулевая, сигнализируя, что результат не помещается в младшую); \
SF/ZF/PF/AF неопределены и не должны использоваться. \
Поскольку `mul` всегда записывает полный двойной результат, он применяется \
в длинной арифметике и криптографических big-integer подпрограммах, где \
старшее слово переносит переполнение.",
            },
        ),
    ),
    (
        "imul",
        entry_t(
            Category::Arithmetic,
            "Signed multiply. The 2- and 3-operand forms (`imul rax, rbx, 7`) skip the implicit-RAX dance; available in x32 (with E.. registers) and x64.",
            "Знаковое умножение. 2- и 3-операндные формы (`imul rax, rbx, 7`) обходят неявный RAX; есть в x32 (с E..) и в x64.",
            super::HintTiers {
                compact_en: "Signed multiply; 2/3-operand forms write only the lower half to dst.",
                compact_ru: "Знаковое умножение; 2/3-операндные формы пишут только младшую половину в dst.",
                educational_en: "\
`imul` has three distinct encodings. \
**1-operand**: `imul src` — signed multiply of the implicit accumulator by `src`, result \
double-width (same layout as `mul` but signed). \
**2-operand**: `imul dst, src` — `dst *= src`, result truncated to operand width; CF/OF \
set if the truncated result differs from the full signed product. \
**3-operand**: `imul dst, src, imm` — `dst = src * imm`, immediate sign-extended; \
convenient for compile-time known multipliers (e.g. struct stride, hash mixing). \
Compilers almost always emit the 2- or 3-operand form because it avoids tying up EDX/RDX. \
The 3-operand form with a power-of-two immediate is often replaced by `shl` + optional \
`add` or `lea` for throughput reasons on older micro-architectures.",
                educational_ru: "\
`imul` имеет три разных кодировки. \
**1-операндная**: `imul src` — знаковое умножение неявного аккумулятора на `src`, \
результат двойной ширины (та же раскладка, что у `mul`, но знаковая). \
**2-операндная**: `imul dst, src` — `dst *= src`, результат усечён до ширины операнда; \
CF/OF выставляются, если усечённый результат отличается от полного знакового произведения. \
**3-операндная**: `imul dst, src, imm` — `dst = src * imm`, иммедиат знаково расширяется; \
удобно для известных на этапе компиляции множителей (шаг структуры, hash mixing). \
Компиляторы почти всегда используют 2- или 3-операндную форму, избегая занятия EDX/RDX. \
3-операндная форма со степенью двойки часто заменяется `shl` + `add` или `lea` из \
соображений пропускной способности на старых микроархитектурах.",
            },
        ),
    ),
    (
        "div",
        entry_gt(
            Category::Arithmetic,
            "Unsigned divide. **x32**: DX:AX / src or EDX:EAX / src. **x64**: adds RDX:RAX / src. Quotient → AX/EAX/RAX, remainder → DX/EDX/RDX. Faults #DE on divide-by-zero or quotient overflow.",
            "Беззнаковое деление. **x32**: DX:AX / src или EDX:EAX / src. **x64**: добавляется RDX:RAX / src. Частное → AX/EAX/RAX, остаток → DX/EDX/RDX. #DE при делении на 0 или переполнении частного.",
            "Anti-debug pattern: deliberate `div` by 0 to raise #DE — the protector handles the SEH itself; if a debugger swallows it instead, the protector knows it's being analysed.",
            "Анти-debug: умышленный `div` на 0 для #DE — протектор сам обрабатывает SEH; если отладчик перехватит исключение, протектор поймёт что его анализируют.",
            super::HintTiers {
                compact_en: "Unsigned rDX:rAX / src; quotient→rAX, remainder→rDX; #DE on /0 or overflow.",
                compact_ru: "Беззнаковое rDX:rAX / src; частное→rAX, остаток→rDX; #DE при /0.",
                educational_en: "\
`div src` performs unsigned integer division of the double-register dividend by `src`. \
The dividend is implicitly `DX:AX` (16-bit), `EDX:EAX` (32-bit), or `RDX:RAX` (64-bit, x64 only). \
Quotient goes into `AX`/`EAX`/`RAX`; remainder into `DX`/`EDX`/`RDX`. \
Before a 32-bit `div eax`, compilers zero-extend with `xor edx, edx` (unsigned) or \
sign-extend with `cdq` (for signed `idiv`). \
A #DE (divide error) exception fires on two conditions: (1) divisor is zero; (2) quotient \
does not fit in the destination register (e.g. dividing a very large `EDX:EAX` by a small \
divisor so the quotient exceeds 2^32-1). \
All flags except CF/OF are undefined after `div`; CF and OF themselves are also undefined.",
                educational_ru: "\
`div src` выполняет беззнаковое целочисленное деление двухрегистрового делимого на `src`. \
Делимое неявно: `DX:AX` (16 бит), `EDX:EAX` (32 бита), `RDX:RAX` (64 бита, только x64). \
Частное → `AX`/`EAX`/`RAX`; остаток → `DX`/`EDX`/`RDX`. \
Перед 32-битным `div eax` компиляторы обнуляют EDX через `xor edx, edx` (беззнаковое) \
или знаково расширяют через `cdq` (для знакового `idiv`). \
Исключение #DE (ошибка деления) возникает при двух условиях: (1) делитель равен нулю; \
(2) частное не умещается в регистре-приёмнике (например, очень большое `EDX:EAX` делится \
на маленький делитель, и частное превышает 2^32-1). \
Все флаги, кроме CF/OF, после `div` неопределены; CF и OF тоже неопределены.",
            },
            super::HintTiers {
                compact_en: "Deliberate div-by-zero raises #DE; protector's SEH catches it, debugger swallows it.",
                compact_ru: "Умышленное деление на 0 даёт #DE; SEH протектора ловит, отладчик поглощает.",
                educational_en: "\
The classic anti-debug trick with `div` plants a deliberate divide-by-zero: the protector \
registers a SEH (Structured Exception Handler) frame, then executes `xor edx, edx; div edx` \
(dividing by zero). \
Under normal execution the handler catches #DE, adjusts EIP past the offending instruction, \
and continues — the program appears to run fine. \
Under a debugger with first-chance exception catching enabled, the debugger intercepts #DE \
before the SEH chain, breaking execution and alerting the analyst. \
The protector detects this by setting a flag *inside* the SEH handler; if control never \
reaches the handler, the flag stays unset and the protector refuses to continue.",
                educational_ru: "\
Классический анти-debug трюк с `div` закладывает умышленное деление на ноль: протектор \
регистрирует SEH-фрейм (Structured Exception Handler), затем выполняет \
`xor edx, edx; div edx` (деление на ноль). \
При нормальном исполнении обработчик перехватывает #DE, сдвигает EIP за проблемную \
инструкцию и продолжает — программа выглядит работающей. \
При наличии отладчика с перехватом исключений первого шанса отладчик перехватывает #DE \
до цепочки SEH, прерывая выполнение и предупреждая аналитика. \
Протектор обнаруживает это по флагу, выставляемому *внутри* SEH-обработчика; \
если управление так и не достигает обработчика, флаг остаётся сброшенным \
и протектор отказывается продолжать.",
            },
        ),
    ),
    (
        "idiv",
        entry_t(
            Category::Arithmetic,
            "Signed divide. Same dividend layout as `div`. Pair with `cdq`/`cqo` to sign-extend the dividend first.",
            "Знаковое деление. Делимое формируется как у `div`. Перед ним обычно `cdq`/`cqo` для расширения знака.",
            super::HintTiers {
                compact_en: "Signed divide: AX/DX:AX/EDX:EAX/RDX:RAX ÷ src; quot→AL/AX/EAX/RAX.",
                compact_ru: "Знаковое деление: AX/DX:AX/EDX:EAX/RDX:RAX ÷ src; частное→AL/AX/EAX/RAX.",
                educational_en: "\
`idiv src` performs signed integer division using an implicit double-width dividend: \
for 8-bit divisor AX÷src, quotient→AL, remainder→AH; for 16-bit DX:AX÷src, \
quotient→AX, remainder→DX; for 32-bit EDX:EAX÷src, quotient→EAX, remainder→EDX; \
for 64-bit (x64 only) RDX:RAX÷src, quotient→RAX, remainder→RDX. \
All flags are undefined after `idiv` — do not rely on CF/OF/ZF/SF/AF/PF. \
Unlike `div` (unsigned), `idiv` can generate a #DE (divide exception) not only on \
divide-by-zero but also when the quotient overflows the destination register \
(e.g. dividing 0x80000000:0x00000000 by -1). \
Always precede with `cdq` (32-bit) or `cqo` (64-bit) to sign-extend EAX/RAX into \
the double-width dividend; using `xor edx, edx` instead (zero-extending) is the \
`div` pattern and silently produces wrong results for negative dividends.",
                educational_ru: "\
`idiv src` выполняет знаковое деление с неявным двойным делимым: \
для 8-битного делителя AX÷src, частное→AL, остаток→AH; для 16-битного DX:AX÷src, \
частное→AX, остаток→DX; для 32-битного EDX:EAX÷src, частное→EAX, остаток→EDX; \
в x64 RDX:RAX÷src, частное→RAX, остаток→RDX. \
Все флаги после `idiv` не определены — не используйте CF/OF/ZF/SF/AF/PF. \
В отличие от `div`, `idiv` может вызвать исключение #DE не только при делении на ноль, \
но и при переполнении частного (например, деление 0x80000000:0 на -1). \
Перед `idiv` всегда нужен `cdq` (32 бит) или `cqo` (64 бит) для знакового расширения \
EAX/RAX; замена на `xor edx, edx` (как в паттерне `div`) даст неверный результат \
для отрицательных делимых.",
            },
        ),
    ),
    (
        "cdq",
        entry_t(
            Category::Arithmetic,
            "Convert Doubleword to Quadword — sign-extend EAX into EDX:EAX. Standard pre-`idiv` setup for 32-bit signed division. Available in both x32 and x64.",
            "Расширить EAX знаком в EDX:EAX. Стандартная подготовка перед 32-битным знаковым `idiv`. Есть в x32 и x64.",
            super::HintTiers {
                compact_en: "Sign-extend EAX → EDX:EAX; pre-idiv setup for 32-bit signed div.",
                compact_ru: "Знаковое расширение EAX → EDX:EAX; подготовка перед 32-битным `idiv`.",
                educational_en: "\
`cdq` replicates bit 31 of EAX into every bit of EDX, forming the 64-bit signed dividend \
EDX:EAX from the 32-bit signed integer in EAX. \
No source operand — the register pair is implicit and fixed. No flags are modified. \
The canonical 32-bit signed division sequence is: `cdq; idiv divisor` — omitting `cdq` \
and using `xor edx, edx` instead (unsigned zero-fill) silently corrupts results when \
EAX is negative. \
In x64 code, `cdq` still operates on EAX/EDX (32-bit mode semantics); the x64-only \
counterpart for 64-bit division is `cqo` (RAX → RDX:RAX). \
`cdq` also appears in non-division context as a compact sign-broadcast: after `cdq`, \
EDX is either 0x00000000 (EAX ≥ 0) or 0xFFFFFFFF (EAX < 0) — a 1-byte sign mask.",
                educational_ru: "\
`cdq` распространяет бит 31 EAX на все биты EDX, формируя 64-битное знаковое делимое \
EDX:EAX из 32-битного EAX. \
Операнды неявные и фиксированные; флаги не меняются. \
Канонический 32-битный знаковый делёж: `cdq; idiv делитель` — если вместо `cdq` \
использовать `xor edx, edx` (беззнаковое расширение), результат для отрицательного EAX \
будет неверным. \
В x64 `cdq` работает с EAX/EDX (32-битная семантика); для 64-битного деления — `cqo` \
(RAX → RDX:RAX). \
В нематематическом контексте `cdq` используют как компактное знаковое вещание: \
после `cdq` EDX равен 0x00000000 (EAX ≥ 0) или 0xFFFFFFFF (EAX < 0) — однобайтная маска знака.",
            },
        ),
    ),
    (
        "cqo",
        entry_t(
            Category::Arithmetic,
            "Convert Quadword to Octword — sign-extend RAX into RDX:RAX. **x64-only**.",
            "Расширить RAX знаком в RDX:RAX. **Только x64**.",
            super::HintTiers {
                compact_en: "Sign-extend RAX → RDX:RAX; pre-idiv setup for 64-bit (x64 only).",
                compact_ru: "Знаковое расширение RAX → RDX:RAX; подготовка перед 64-битным `idiv` (только x64).",
                educational_en: "\
`cqo` replicates bit 63 of RAX into every bit of RDX, forming the 128-bit signed \
dividend RDX:RAX. It is the x64-only counterpart to `cdq`. \
No source operand; no flags modified. \
The canonical 64-bit signed division sequence is: `cqo; idiv divisor64` — without `cqo`, \
RDX contains stale data and the division result is undefined. \
Because `cqo` is single-byte (REX.W + 0x99), it is also used as a compact sign-broadcast: \
after `cqo`, RDX is 0 (RAX ≥ 0) or all-ones (RAX < 0). \
The 32-bit analogue `cdq` (EAX→EDX:EAX) is available in both x32 and x64; \
the 16-bit analogue `cwd` (AX→DX:AX) is rarely seen outside legacy code.",
                educational_ru: "\
`cqo` распространяет бит 63 RAX на все биты RDX, формируя 128-битное знаковое делимое \
RDX:RAX. Это x64-аналог `cdq`. \
Операнды неявные; флаги не меняются. \
Канонический 64-битный знаковый делёж: `cqo; idiv делитель64` — без `cqo` RDX содержит \
устаревшие данные и результат деления не определён. \
Поскольку `cqo` однобайтная (REX.W + 0x99), она также используется как компактное \
знаковое вещание: после `cqo` RDX равен 0 (RAX ≥ 0) или 0xFFFFFFFFFFFFFFFF (RAX < 0). \
32-битный аналог `cdq` (EAX→EDX:EAX) доступен в x32 и x64; \
16-битный `cwd` (AX→DX:AX) встречается только в устаревшем коде.",
            },
        ),
    ),
    // ── Logic / shifts ───────────────────────────────────────────────────
    (
        "and",
        entry_t(
            Category::Logic,
            "Bitwise AND. Common idiom: mask off bits, or `and reg, reg` to test for zero (sets ZF). x32/x64 share the encoding.",
            "Побитовое И. Часто: маскирование битов или `and reg, reg` для проверки на ноль (выставляет ZF). x32/x64 кодируется одинаково.",
            super::HintTiers {
                compact_en: "dst &= src; clears CF/OF, updates SF/ZF/PF; AF undefined.",
                compact_ru: "dst &= src; сбрасывает CF/OF, обновляет SF/ZF/PF; AF неопределён.",
                educational_en: "\
`and dst, src` computes the bitwise AND and stores it in `dst`. CF and OF are always \
cleared; SF, ZF, and PF are updated from the result; AF is undefined. \
The most common uses: masking bits (`and eax, 0x0F` — keep low nibble), checking alignment \
(`and rsp, -16` aligns the stack to 16 bytes by clearing the low 4 bits), and testing a \
single bit (`and eax, 0x80; jnz …`). \
`and reg, reg` is a zero test with flag side effects — sets ZF=1 when the register is zero, \
which is sometimes preferred over `test reg, reg` in handwritten asm to avoid a separate \
`cmp`. \
`and reg, -1` is a no-op on the value but refreshes SF/ZF/CF; compilers occasionally emit \
it to canonicalise flags before a conditional branch.",
                educational_ru: "\
`and dst, src` вычисляет побитовое И и сохраняет в `dst`. CF и OF всегда сбрасываются; \
SF, ZF, PF обновляются по результату; AF неопределён. \
Самые частые применения: маскирование битов (`and eax, 0x0F` — оставить младший ниббл), \
проверка выравнивания (`and rsp, -16` выравнивает стек по 16, обнуляя 4 младших бита), \
тест бита (`and eax, 0x80; jnz …`). \
`and reg, reg` — тест на ноль с побочными флагами: ZF=1, когда регистр равен нулю; \
иногда предпочтительнее `test reg, reg` в ручном asm, чтобы не добавлять отдельный `cmp`. \
`and reg, -1` не меняет значение, но обновляет SF/ZF/CF; компиляторы иногда генерируют \
это для нормализации флагов перед условным переходом.",
            },
        ),
    ),
    (
        "or",
        entry_t(
            Category::Logic,
            "Bitwise OR. `or reg, reg` is sometimes used as a non-zero test (sets ZF). `or reg, -1` produces an all-ones value cheaply.",
            "Побитовое ИЛИ. `or reg, reg` иногда используется как тест на не-ноль (выставляет ZF). `or reg, -1` быстро даёт значение со всеми единицами.",
            super::HintTiers {
                compact_en: "dst |= src; clears CF/OF, updates SF/ZF/PF; or reg,-1 = all-ones.",
                compact_ru: "dst |= src; сбрасывает CF/OF, обновляет SF/ZF/PF; or reg,-1 = все единицы.",
                educational_en: "\
`or dst, src` computes the bitwise OR and stores it in `dst`. Like `and`, it always clears \
CF and OF; SF, ZF, and PF reflect the result; AF is undefined. \
Common patterns: setting specific bits (`or eax, 0x01` — set low bit), constructing bitmasks, \
and the POSIX `open` call where flag arguments are OR'd together. \
`or reg, reg` is a zero test identical in effect to `test reg, reg` but with the flags \
semantics of `or` rather than `and` — still sets ZF=1 on zero and is often seen in NASM \
hand-written code. \
`or eax, -1` (encoding: `83 /1 FF`) loads -1 (all-ones) into EAX by ORing with 0xFFFFFFFF, \
but `mov eax, -1` is usually shorter; the `or` form is preferred when the upper bits \
may already be partially set and the author wants to guarantee all-ones without caring \
about the prior value.",
                educational_ru: "\
`or dst, src` вычисляет побитовое ИЛИ и сохраняет в `dst`. Как и `and`, всегда сбрасывает \
CF и OF; SF, ZF, PF отражают результат; AF неопределён. \
Типичные паттерны: установка конкретных битов (`or eax, 0x01` — установить младший бит), \
построение битовых масок, POSIX-вызов `open`, где флаги аргументов объединяются через ИЛИ. \
`or reg, reg` — тест на ноль, идентичный по эффекту `test reg, reg`, но с семантикой \
флагов `or`, а не `and` — также выставляет ZF=1 при нуле; часто встречается в ручном \
NASM-коде. \
`or eax, -1` (кодировка: `83 /1 FF`) загружает -1 (все единицы) в EAX, применяя ИЛИ с \
0xFFFFFFFF, но `mov eax, -1` обычно короче; форма с `or` предпочтительна, когда старшие \
биты уже могут быть частично установлены и автор хочет гарантировать все единицы, \
не заботясь о предшествующем значении.",
            },
        ),
    ),
    (
        "xor",
        entry_gt(
            Category::Logic,
            "Bitwise XOR. Idiomatic zero-out: `xor eax, eax` (smaller encoding than `mov eax, 0`, breaks the dependency chain on the renamer). Same idiom works in x64 with `xor rax, rax`.",
            "Побитовое XOR. Идиома обнуления: `xor eax, eax` (короче `mov eax, 0`, разрывает цепочку зависимостей в renamer). Аналогично в x64: `xor rax, rax`.",
            "VMProtect-style obfuscation: `xor reg, X; xor reg, X` cancels out — long sequences of paired XORs with the same constant are dead code introduced for confusion.",
            "VMProtect-обфускация: `xor reg, X; xor reg, X` гасит сама себя — длинные цепочки парных XOR с одной константой — это вставленный мёртвый код для запутывания.",
            super::HintTiers {
                compact_en: "dst ^= src; clears CF/OF; xor reg,reg = zero-out idiom.",
                compact_ru: "dst ^= src; сбрасывает CF/OF; xor reg,reg = идиома обнуления.",
                educational_en: "\
`xor dst, src` computes the bitwise exclusive-OR, always clearing CF and OF; SF, ZF, PF \
are updated; AF is undefined. \
`xor eax, eax` is the canonical register-zeroing idiom: the encoding (2 bytes: `31 C0`) is \
shorter than `mov eax, 0` (5 bytes), and on modern CPUs with register renaming the processor \
recognises it as a zeroing idiom, breaking the false dependency on the prior `eax` value — \
it is handled in the rename stage without a real ALU operation. \
`xor rax, rax` in x64 also zero-extends into the full 64-bit RAX via the implicit \
zero-extension rule of 32-bit register writes. \
XOR is also the workhorse of encryption and hash mixing: `xor`-based ciphers (XOR stream \
cipher, RC4, ChaCha20 core) rely on `xor` being its own inverse.",
                educational_ru: "\
`xor dst, src` вычисляет побитовое исключающее ИЛИ, всегда сбрасывая CF и OF; SF, ZF, PF \
обновляются; AF неопределён. \
`xor eax, eax` — каноническая идиома обнуления регистра: кодировка (2 байта: `31 C0`) \
короче `mov eax, 0` (5 байт), а на современных CPU с переименованием регистров процессор \
распознаёт её как zeroing-идиому, разрывая ложную зависимость от предыдущего значения `eax` — \
обрабатывается на этапе переименования без реальной ALU-операции. \
`xor rax, rax` в x64 также обнуляет полный RAX благодаря неявному zero-extension при \
записи 32-битного регистра. \
XOR — рабочая лошадка шифрования и hash mixing: XOR-шифры (потоковый XOR, RC4, ядро \
ChaCha20) опираются на то, что XOR является обратным сам к себе.",
            },
            super::HintTiers {
                compact_en: "Paired xor reg,X; xor reg,X = dead code inserted for obfuscation.",
                compact_ru: "Парный xor reg,X; xor reg,X = мёртвый код для запутывания.",
                educational_en: "\
Because `xor` is its own inverse, mutation engines trivially generate pairs \
`xor reg, KEY; … dead code … xor reg, KEY` that cancel each other, preserving the \
register value while padding the binary with plausible-looking instructions. \
Long XOR-key shuffles (`xor eax, KEY1; xor eax, KEY2; xor eax, KEY1`) also collapse \
via XOR associativity to a single `xor eax, KEY2`. \
When tracing obfuscated code, build a symbolic XOR accumulator for each register: \
track the running XOR of all applied constants and simplify adjacent pairs before \
trying to understand the intent of the computation.",
                educational_ru: "\
Поскольку XOR является обратным сам к себе, мутационные движки тривиально генерируют \
пары `xor reg, KEY; … мёртвый код … xor reg, KEY`, которые взаимно уничтожаются, \
сохраняя значение регистра и раздувая бинарник правдоподобно выглядящими инструкциями. \
Длинные XOR-шаффлы (`xor eax, KEY1; xor eax, KEY2; xor eax, KEY1`) также сворачиваются \
по XOR-ассоциативности в одиночный `xor eax, KEY2`. \
При трассировке обфусцированного кода ведите символьный XOR-аккумулятор для каждого \
регистра: отслеживайте накопленный XOR всех применённых констант и упрощайте соседние \
пары перед тем, как анализировать смысл вычисления.",
            },
        ),
    ),
    (
        "not",
        entry_t(
            Category::Logic,
            "Bitwise NOT (one's complement). Flags untouched — pair with `inc` for two's complement (`not reg; inc reg` ≡ `neg reg`).",
            "Побитовое НЕ (доп. до единицы). Флаги не меняет — для дополнения до двух нужно `inc` следом (`not reg; inc reg` ≡ `neg reg`).",
            super::HintTiers {
                compact_en: "Bitwise NOT (one's complement); no flags changed.",
                compact_ru: "Побитовое НЕ (дополнение до единицы); флаги не изменяются.",
                educational_en: "\
`not dst` flips every bit of `dst` (one's complement negation) and writes the result \
back. Crucially, NO flags are modified — not CF, not ZF, not SF, not OF. \
This flag-preservation distinguishes `not` from `neg` (which updates all arithmetic flags). \
The two-instruction sequence `not reg; inc reg` is equivalent to `neg reg` — compilers \
sometimes use it to avoid touching flags when only the value, not the flags, must change. \
Obfuscators exploit flag-preservation by inserting `not` before a conditional branch to \
scramble the value in a register without affecting the branch condition. \
`not reg` followed by `and reg, mask` is also used to build bit-clear operations \
(equivalent to `andn`, which requires BMI1).",
                educational_ru: "\
`not dst` инвертирует каждый бит `dst` (дополнение до единицы) и записывает результат. \
Флаги НЕ изменяются — ни CF, ни ZF, ни SF, ни OF. \
Это отличает `not` от `neg`, который обновляет все арифметические флаги. \
Последовательность `not reg; inc reg` эквивалентна `neg reg` — компиляторы иногда \
используют её, чтобы не трогать флаги. \
Обфускаторы используют сохранение флагов, вставляя `not` перед условным переходом: \
регистр искажается, но ветвление остаётся корректным. \
`not reg` + `and reg, mask` реализует сброс битов (аналог `andn` из BMI1).",
            },
        ),
    ),
    (
        "shl",
        entry_t(
            Category::Logic,
            "Shift Left logical — fills low bits with 0. Equivalent to multiplying by 2^count for unsigned values. The count operand is masked to 5 bits in x32, 6 bits in x64 (so `shl rax, 64` is actually `shl rax, 0`).",
            "Логический сдвиг влево — младшие биты заполняются нулями. Для беззнаковых = умножение на 2^count. Счётчик маскируется до 5 бит в x32 и 6 бит в x64 (поэтому `shl rax, 64` = `shl rax, 0`).",
            super::HintTiers {
                compact_en: "Shift-left logical; fills 0 from right; count masked to 5/6 bits.",
                compact_ru: "Логический сдвиг влево; заполняет нулями справа; счётчик маскируется до 5/6 бит.",
                educational_en: "\
`shl dst, count` shifts `dst` left by `count` positions, filling vacated low bits with 0. \
The last bit shifted out goes to CF. OF is defined only for a count of 1: it is set if \
the sign bit changed, cleared otherwise; for count>1 OF is undefined. \
The count is masked: bits 4:0 in x32 (0..31), bits 5:0 in x64 (0..63) — so `shl eax, 32` \
performs no shift (count becomes 0), a common source of off-by-one bugs in portable code. \
`shl reg, 1` is equivalent to `add reg, reg` (same bits, same carry), and older compilers \
emitted the `add` form for that reason; modern compilers always prefer `shl`. \
For signed values, `shl` behaves like multiplication by 2^count only when no overflow \
occurs — overflow is silent (no trap), just as in C undefined behaviour for signed left shift.",
                educational_ru: "\
`shl dst, count` сдвигает `dst` влево на `count` позиций, заполняя освободившиеся \
младшие биты нулями. Последний вышедший бит попадает в CF. \
OF определён только для count=1: выставляется если знаковый бит изменился, иначе сбрасывается; \
для count>1 OF не определён. \
Счётчик маскируется: биты 4:0 в x32 (0..31), биты 5:0 в x64 (0..63) — \
`shl eax, 32` не выполняет сдвига (count становится 0), что является типичной ошибкой. \
`shl reg, 1` эквивалентно `add reg, reg`; старые компиляторы предпочитали `add`; \
современные всегда используют `shl`. \
Для знаковых значений `shl` ведёт себя как умножение на 2^count только без переполнения — \
переполнение молчаливо (нет исключения), как в C для UB при левом сдвиге знакового.",
            },
        ),
    ),
    (
        "sal",
        entry_t(
            Category::Logic,
            "Shift Arithmetic Left — identical encoding to `shl`. The mnemonic is preserved for symmetry with `sar`.",
            "Арифметический сдвиг влево — кодировка та же, что у `shl`. Мнемоника оставлена для симметрии с `sar`.",
            super::HintTiers {
                compact_en: "Identical to shl (same opcode); mnemonic kept for sar symmetry.",
                compact_ru: "То же, что `shl` (одинаковый опкод); мнемоника оставлена для симметрии с `sar`.",
                educational_en: "\
`sal` and `shl` are architectural aliases: they share the same opcode (`D0–D3 /4`), the \
same operand forms, and produce bitwise-identical results. \
The Intel SDM documents both names, noting that `sal` is provided purely for symmetry \
with `sar` in source code. \
Disassemblers may show either name depending on their preference; GNU `objdump` emits `shl`, \
while Intel-syntax assemblers traditionally accept both. \
Because the encoding is identical, any analysis of `shl` applies unchanged to `sal` — \
count masking (5 bits x32 / 6 bits x64), CF from last shifted-out bit, OF undefined for \
count>1.",
                educational_ru: "\
`sal` и `shl` — архитектурные псевдонимы: одинаковый опкод (`D0–D3 /4`), одинаковые \
формы операндов, побитово идентичные результаты. \
Intel SDM документирует оба имени, отмечая, что `sal` предоставлена для симметрии \
с `sar` в исходном коде. \
Дизассемблеры могут показывать любое из имён: GNU `objdump` выводит `shl`, \
Intel-синтаксические ассемблеры принимают оба. \
Поскольку кодировка идентична, весь анализ `shl` применим к `sal` без изменений — \
маскирование счётчика, CF из последнего вышедшего бита, OF не определён при count>1.",
            },
        ),
    ),
    (
        "shr",
        entry_t(
            Category::Logic,
            "Shift Right logical — fills high bits with 0. Unsigned divide by 2^count. Same count-masking rules as `shl`.",
            "Логический сдвиг вправо — старшие биты заполняются нулями. Беззнаковое деление на 2^count. Маскирование счётчика как у `shl`.",
            super::HintTiers {
                compact_en: "Shift-right logical; fills 0 from left; unsigned divide by 2^count.",
                compact_ru: "Логический сдвиг вправо; заполняет нулями слева; беззнаковое деление на 2^count.",
                educational_en: "\
`shr dst, count` shifts `dst` right by `count` positions, filling vacated high bits with 0. \
The last bit shifted out goes to CF. OF is defined only for count=1: set if the original \
sign bit was 1, cleared otherwise; for count>1 OF is undefined. \
Count masking: bits 4:0 in x32, bits 5:0 in x64 — same rules as `shl`. \
`shr` implements *unsigned* right shift: it divides by 2^count (truncating toward zero) \
for unsigned values but corrupts signed negative values (fills with 0, not sign bit). \
Contrast `sar` which sign-fills and implements signed divide-by-2^count rounding toward −∞. \
In optimised code, `shr reg, 1` can appear as the second step of a branchless median or \
average: `add; shr 1` for unsigned average without overflow.",
                educational_ru: "\
`shr dst, count` сдвигает `dst` вправо на `count` позиций, заполняя освободившиеся \
старшие биты нулями. Последний вышедший бит попадает в CF. \
OF определён только при count=1: выставляется если исходный знаковый бит был 1; при count>1 OF не определён. \
Маскирование счётчика: биты 4:0 в x32, биты 5:0 в x64 — те же правила, что у `shl`. \
`shr` — *беззнаковый* сдвиг вправо: делит на 2^count (усечение к нулю) для беззнаковых, \
но портит знаковые отрицательные (заполняет нулями, а не знаком). \
Для знакового деления используйте `sar` (знаковое заполнение, округление к −∞). \
В оптимизированном коде `shr reg, 1` встречается как второй шаг безветвевого среднего: \
`add; shr 1` — беззнаковое среднее без переполнения.",
            },
        ),
    ),
    (
        "sar",
        entry_t(
            Category::Logic,
            "Shift Arithmetic Right — replicates the sign bit, preserving sign. Signed divide by 2^count (rounds toward −∞, NOT toward 0).",
            "Арифметический сдвиг вправо — старший бит дублируется, знак сохраняется. Знаковое деление на 2^count (к −∞, НЕ к 0).",
            super::HintTiers {
                compact_en: "Shift-right arithmetic; preserves sign; signed divide by 2^count.",
                compact_ru: "Арифметический сдвиг вправо; сохраняет знак; знаковое деление на 2^count.",
                educational_en: "\
`sar dst, count` shifts `dst` right by `count` positions, replicating the most-significant \
(sign) bit into vacated high positions. The last bit shifted out goes to CF. \
For count=1, OF is cleared (sign is preserved by definition); for count>1 OF is undefined. \
`sar` implements signed integer division by 2^count, but rounds toward −∞ (floor division), \
NOT toward zero as C's `/` operator requires — `sar eax, 1` on -1 yields -1, not 0. \
Compilers compensate: when dividing a signed value by a power of two, they emit \
`mov ecx, eax; sar ecx, 31; and ecx, (divisor-1); add eax, ecx; sar eax, n` to \
implement truncation-toward-zero semantics. \
Count masking follows the same rules as `shl`/`shr` (5 bits x32, 6 bits x64).",
                educational_ru: "\
`sar dst, count` сдвигает `dst` вправо на `count` позиций, копируя старший (знаковый) \
бит в освободившиеся старшие позиции. Последний вышедший бит → CF. \
При count=1 OF сбрасывается (знак по определению сохраняется); при count>1 OF не определён. \
`sar` реализует знаковое деление на 2^count, но округляет к −∞ (floor-деление), \
а НЕ к нулю, как оператор `/` в C: `sar eax, 1` от -1 даёт -1, а не 0. \
Компиляторы это учитывают: при делении знакового значения на степень двойки они генерируют \
`mov ecx, eax; sar ecx, 31; and ecx, (делитель-1); add eax, ecx; sar eax, n` \
для реализации усечения к нулю. \
Маскирование счётчика: те же правила, что у `shl`/`shr` (5 бит x32, 6 бит x64).",
            },
        ),
    ),
    (
        "rol",
        entry_gt(
            Category::Logic,
            "Rotate Left — bits cycled out of the high end re-enter at the low end (no carry chain).",
            "Циклический сдвиг влево — биты, ушедшие со старшего конца, возвращаются с младшего (без участия CF).",
            "`rol reg, 0` is a multi-byte no-op — mutators inject zero-rotate filler that disassembles to a real opcode but does nothing.",
            "`rol reg, 0` — многобайтный no-op; мутаторы вставляют поворот на 0 как заполнитель, выглядит как реальная инструкция, но ничего не делает.",
            super::HintTiers {
                compact_en: "Rotate left; high bits wrap to low; CF = last bit rotated out.",
                compact_ru: "Циклический сдвиг влево; старшие биты переходят в младшие; CF = последний вышедший бит.",
                educational_en: "\
`rol dst, count` rotates `dst` left by `count` bit positions: bits shifted out of the \
most-significant position wrap around to the least-significant position. \
CF is set to the last bit rotated out (equal to bit 0 of the result after the rotation). \
OF is defined only for count=1: set if the rotation changed the sign bit (XOR of new MSB \
and CF). \
`rol` does NOT thread through CF — that is `rcl`. \
Count masking: bits 4:0 in x32, bits 5:0 in x64 — same as shift instructions. \
Common use: hash mixing, bitfield assembly, crypto (SHA-256 uses `ror`/`rol` on 32-bit \
words), and obfuscator code-scrambling (rotate-XOR chains to hide constants).",
                educational_ru: "\
`rol dst, count` циклически сдвигает `dst` влево на `count` позиций: биты, вышедшие \
со старшего конца, возвращаются с младшего. \
CF устанавливается в последний вышедший бит (равен биту 0 результата после поворота). \
OF определён только при count=1: выставляется если поворот изменил знаковый бит \
(XOR нового MSB и CF). \
`rol` не задействует CF в цепочке — это делает `rcl`. \
Маскирование счётчика: биты 4:0 в x32, биты 5:0 в x64 — как у сдвиговых инструкций. \
Применения: хеш-перемешивание, сборка битовых полей, криптография (SHA-256 использует \
`ror`/`rol` на 32-битных словах), обфускация (rotate-XOR цепочки для сокрытия констант).",
            },
            super::HintTiers {
                compact_en: "`rol reg, 0` = multi-byte no-op; mutators inject it as junk filler.",
                compact_ru: "`rol reg, 0` — многобайтный no-op; мутаторы вставляют как мусорный заполнитель.",
                educational_en: "\
`rol reg, 0` performs zero rotations — the value is unchanged, but the instruction \
still occupies 3 bytes (opcode + ModRM + imm8) and executes without effect. \
Code-mutation engines and anti-disassembly tools inject these zero-rotate fillers to \
increase apparent code size, break signature scanning, and confuse linear-sweep \
disassemblers that treat every decoded byte as a real instruction. \
When `rol reg, 0` appears frequently in a binary, treat it as an obfuscation marker — \
the surrounding instructions likely form the real payload.",
                educational_ru: "\
`rol reg, 0` выполняет ноль поворотов — значение не меняется, но инструкция занимает \
3 байта (опкод + ModRM + imm8) и выполняется без эффекта. \
Движки мутации кода и анти-дизассемблирования вставляют такие нулевые повороты, чтобы \
увеличить видимый размер кода, обмануть сигнатурный анализ и запутать линейные \
дизассемблеры. \
Если `rol reg, 0` часто встречается в бинарнике, считайте это маркером обфускации — \
реальная нагрузка, вероятно, находится в соседних инструкциях.",
            },
        ),
    ),
    (
        "ror",
        entry_t(
            Category::Logic,
            "Rotate Right — bits cycled out of the low end re-enter at the high end. `ror` is also a building block for crypto-style scrambling in obfuscators.",
            "Циклический сдвиг вправо — биты, ушедшие с младшего конца, возвращаются со старшего. `ror` часто используют в крипто-обфускации.",
            super::HintTiers {
                compact_en: "Rotate right; low bits wrap to high; CF = last bit rotated out.",
                compact_ru: "Циклический сдвиг вправо; младшие биты переходят в старшие; CF = последний вышедший бит.",
                educational_en: "\
`ror dst, count` rotates `dst` right by `count` bit positions: bits shifted out of the \
least-significant position wrap to the most-significant position. \
CF is set to the last bit rotated out (equal to the new MSB after the rotation). \
OF is defined only for count=1: XOR of the two most-significant bits of the result. \
`ror` does NOT thread through CF — that is `rcr`; `ror` is purely self-contained. \
Count masking: bits 4:0 in x32, bits 5:0 in x64 (so `ror eax, 32` = no-op). \
SHA-256 round function uses `ror` on 32-bit words (Σ0, Σ1, σ0, σ1 terms); \
obfuscators use `ror`/`xor` chains to encode integer constants that would be easily \
spotted if loaded directly with `mov imm`.",
                educational_ru: "\
`ror dst, count` циклически сдвигает `dst` вправо на `count` позиций: биты, вышедшие \
с младшего конца, возвращаются на старший. \
CF устанавливается в последний вышедший бит (равен новому MSB после поворота). \
OF определён только при count=1: XOR двух старших битов результата. \
`ror` не задействует CF в цепочке — это делает `rcr`; `ror` полностью самодостаточен. \
Маскирование счётчика: биты 4:0 в x32, биты 5:0 в x64 (`ror eax, 32` = no-op). \
SHA-256 использует `ror` на 32-битных словах; обфускаторы применяют цепочки `ror`/`xor` \
для кодирования целочисленных констант, которые иначе были бы легко распознаны.",
            },
        ),
    ),
    (
        "rcl",
        entry_t(
            Category::Logic,
            "Rotate through Carry Left — CF participates in the rotation, useful for multi-precision shifts.",
            "Циклический сдвиг влево через CF — флаг переноса участвует, удобно для многоразрядных сдвигов.",
            super::HintTiers {
                compact_en: "Rotate-left through CF; n+1 bit rotation chain; multi-precision shifts.",
                compact_ru: "Циклический сдвиг влево через CF; цепочка n+1 бит; многоразрядные сдвиги.",
                educational_en: "\
`rcl dst, count` performs a left rotation where CF acts as an extra bit, making the \
effective rotation width `operand-size + 1` bits. \
Each step: the MSB shifts into CF; the old CF value shifts into the LSB of `dst`. \
This makes `rcl` the natural companion to `adc`/`sbb` for multi-precision shift: \
`shl lo, 1; rcl hi, 1` shifts a 64-bit value in `lo:hi` left by 1 without losing the \
carry bit between the two words. \
OF is defined only for count=1: XOR of the new MSB and the new CF. \
`rcl` is significantly slower than `shl`/`rol` on most micro-architectures because \
the carry-in dependency creates a data hazard; avoid in hot paths.",
                educational_ru: "\
`rcl dst, count` выполняет левый поворот, в котором CF участвует как дополнительный бит, \
увеличивая эффективную ширину поворота до `размер_операнда + 1` бит. \
Каждый шаг: MSB переходит в CF; старое значение CF переходит в LSB `dst`. \
Это делает `rcl` естественным спутником `adc`/`sbb` для многоразрядного сдвига: \
`shl lo, 1; rcl hi, 1` сдвигает 64-битное значение в `lo:hi` влево на 1 бит без потери \
бита переноса между словами. \
OF определён только при count=1: XOR нового MSB и нового CF. \
`rcl` значительно медленнее `shl`/`rol` на большинстве микроархитектур из-за зависимости \
по carry-in; избегайте в горячих путях.",
            },
        ),
    ),
    (
        "rcr",
        entry_t(
            Category::Logic,
            "Rotate through Carry Right — counterpart to `rcl`.",
            "Циклический сдвиг вправо через CF — парный к `rcl`.",
            super::HintTiers {
                compact_en: "Rotate-right through CF; n+1 bit rotation; multi-precision shifts.",
                compact_ru: "Циклический сдвиг вправо через CF; цепочка n+1 бит; многоразрядные сдвиги.",
                educational_en: "\
`rcr dst, count` is the right-direction counterpart to `rcl`: CF acts as the extra bit \
on the most-significant side, making effective rotation width `operand-size + 1`. \
Each step: the LSB shifts into CF; the old CF value shifts into the MSB of `dst`. \
Multi-precision right shift: `rcr hi, 1; shr lo, 1` shifts a 64-bit `hi:lo` pair right \
by 1, threading the carry from the high word into the low word via CF. \
OF is defined only for count=1: XOR of the two most-significant bits of the result. \
Like `rcl`, `rcr` is slower than `ror`/`shr` on most CPUs due to the carry-in dependency; \
prefer `shrd` for multi-precision right shifts in performance-critical code.",
                educational_ru: "\
`rcr dst, count` — правое направление, парное к `rcl`: CF участвует как дополнительный \
бит на старшей стороне, увеличивая эффективную ширину до `размер_операнда + 1`. \
Каждый шаг: LSB переходит в CF; старое значение CF переходит в MSB `dst`. \
Многоразрядный сдвиг вправо: `rcr hi, 1; shr lo, 1` сдвигает пару `hi:lo` (64 бит) \
вправо на 1, протаскивая перенос из старшего слова в младшее через CF. \
OF определён только при count=1: XOR двух старших битов результата. \
Как и `rcl`, `rcr` медленнее `ror`/`shr` из-за зависимости по carry-in; \
для производительных многоразрядных сдвигов предпочтительна `shrd`.",
            },
        ),
    ),
    // ── Compare / test ───────────────────────────────────────────────────
    (
        "cmp",
        entry_t(
            Category::Compare,
            "Compare = subtract without storing the result; only the flags update. Followed by a Jcc to branch on the comparison. Identical in x32 and x64.",
            "Сравнение = вычитание без записи результата; меняются только флаги. Обычно за ним идёт Jcc. Одинаково в x32 и x64.",
            super::HintTiers {
                compact_en: "Flags = dst - src (no write); use Jcc on ZF/CF/SF/OF to branch.",
                compact_ru: "Флаги = dst - src (запись не происходит); используйте Jcc по ZF/CF/SF/OF.",
                educational_en: "\
`cmp dst, src` is identical to `sub dst, src` except the result is discarded — only the \
six arithmetic flags are written: CF (unsigned borrow), OF (signed overflow), ZF (equality), \
SF (sign), PF (parity), AF (half-carry). \
After `cmp`, the correct branch conditions are: `je`/`jne` for equality, `jl`/`jge` for \
signed less/greater-or-equal (SF≠OF / SF=OF), `jb`/`jae` for unsigned below/above-or-equal \
(CF=1 / CF=0). \
Immediate operand encoding is the same as `sub`: 8-bit sign-extended (`83 /7 ib`) and \
32-bit (`81 /7 id`). In x64 `cmp rax, imm32` sign-extends the 32-bit immediate to 64 bits. \
`cmp reg, reg` with the *same* register always yields ZF=1, CF=0, OF=0 — a guaranteed \
branch condition used by compilers to materialise unconditional branches or to zero flags.",
                educational_ru: "\
`cmp dst, src` идентичен `sub dst, src`, за исключением того, что результат отбрасывается — \
записываются только шесть арифметических флагов: CF (беззнаковый заём), OF (знаковое \
переполнение), ZF (равенство), SF (знак), PF (чётность), AF (полуперенос). \
После `cmp` правильные условия перехода: `je`/`jne` — равенство, `jl`/`jge` — знаковое \
меньше/больше-или-равно (SF≠OF / SF=OF), `jb`/`jae` — беззнаковое ниже/выше-или-равно \
(CF=1 / CF=0). \
Кодировка иммедиата та же, что у `sub`: 8-битный знаково-расширенный (`83 /7 ib`) и \
32-битный (`81 /7 id`). В x64 `cmp rax, imm32` знаково расширяет 32-битный иммедиат до 64. \
`cmp reg, reg` с *одним и тем же* регистром всегда даёт ZF=1, CF=0, OF=0 — гарантированное \
условие перехода, используемое компиляторами для материализации безусловных ветвей \
или обнуления флагов.",
            },
        ),
    ),
    (
        "test",
        entry_gt(
            Category::Compare,
            "Bitwise AND without storing the result; only the flags update. Idiomatic zero/non-zero check: `test reg, reg` (ZF=1 ⇔ reg=0).",
            "Побитовое И без записи результата; меняются только флаги. Идиоматичная проверка на 0: `test reg, reg` (ZF=1 ⇔ reg=0).",
            "After a `call`, `test eax, eax / je …` is the universal \"check return value for NULL\" pattern in Win API code (handles, pointers).",
            "После `call`, `test eax, eax / je …` — универсальный паттерн \"проверка на NULL\" в Win API коде (handles, указатели).",
            super::HintTiers {
                compact_en: "Flags = dst & src (no write); CF/OF cleared; ZF=1 ↔ (dst & src)==0.",
                compact_ru: "Флаги = dst & src (запись не происходит); CF/OF=0; ZF=1 ↔ (dst & src)==0.",
                educational_en: "\
`test dst, src` performs a bitwise AND and discards the result, updating only flags: \
CF and OF are always cleared; SF, ZF, and PF reflect the AND result; AF is undefined. \
The canonical uses: `test reg, reg` checks if a register is zero (ZF=1) or non-zero (ZF=0) \
without a `cmp reg, 0` — it is both shorter and faster. \
`test eax, 1` checks whether EAX is odd (ZF=0 if bit 0 set). \
`test eax, eax; js …` branches on the sign bit of EAX. \
For a single-bit test, `test reg, (1 << N)` is the idiomatic form since it avoids a `bt` \
instruction and gives the result in ZF directly, which all Jcc variants consume. \
In Rust `if x == 0` / `if x != 0` on integer types typically compiles to `test`+`je`/`jne`.",
                educational_ru: "\
`test dst, src` выполняет побитовое И и отбрасывает результат, обновляя только флаги: \
CF и OF всегда сбрасываются; SF, ZF, PF отражают результат И; AF неопределён. \
Канонические применения: `test reg, reg` проверяет, равен ли регистр нулю (ZF=1) или нет \
(ZF=0) без `cmp reg, 0` — и короче, и быстрее. \
`test eax, 1` проверяет нечётность EAX (ZF=0, если бит 0 установлен). \
`test eax, eax; js …` выполняет переход по знаковому биту EAX. \
Для проверки одного бита `test reg, (1 << N)` — идиоматичная форма, так как не требует `bt` \
и помещает результат прямо в ZF, который потребляют все варианты Jcc. \
В Rust `if x == 0` / `if x != 0` для целых типов обычно компилируется в `test`+`je`/`jne`.",
            },
            super::HintTiers {
                compact_en: "`test eax,eax; je` after call = universal NULL/error-code check in WinAPI.",
                compact_ru: "`test eax,eax; je` после call = универсальная проверка NULL/ошибки в WinAPI.",
                educational_en: "\
The sequence `call SomeWinApi; test eax, eax; je failure_label` is the Win32 idiom for \
checking a BOOL or HANDLE return value: WinAPI functions return 0 (FALSE/NULL/INVALID) on \
failure, non-zero on success. \
`test eax, eax` is preferred over `cmp eax, 0` because it is one byte shorter \
(`85 C0` vs `83 F8 00`) and avoids a micro-architectural dependency on the immediate decoder. \
The same pattern applies to Rust `Option`-returning FFI wrappers where a `NULL` pointer \
maps to `None`: the compiler generates `test rax, rax; je` to check the returned pointer.",
                educational_ru: "\
Последовательность `call SomeWinApi; test eax, eax; je failure_label` — Win32-идиома \
проверки возвращаемого значения типа BOOL или HANDLE: WinAPI-функции возвращают 0 \
(FALSE/NULL/INVALID) при ошибке, ненулевое — при успехе. \
`test eax, eax` предпочтительнее `cmp eax, 0`, так как на один байт короче \
(`85 C0` против `83 F8 00`) и не нагружает декодер иммедиата. \
Тот же паттерн применяется в Rust-обёртках FFI, возвращающих `Option`: если \
нулевой указатель соответствует `None`, компилятор генерирует `test rax, rax; je`.",
            },
        ),
    ),
    // ── Bit operations ───────────────────────────────────────────────────
    (
        "bt",
        entry_t(
            Category::BitOp,
            "Bit Test — copy the selected bit of dest into CF. Read-only.",
            "Проверка бита — выбранный бит приёмника копируется в CF. Только чтение.",
            super::HintTiers {
                compact_en: "Bit Test: CF = bit[base, offset]; read-only; supports LOCK with mem.",
                compact_ru: "Проверка бита: CF = bit[base, offset]; только чтение; поддерживает LOCK с памятью.",
                educational_en: "\
`bt base, offset` copies the bit at position `offset` within `base` into CF; `base` is \
unchanged. When `base` is a register, `offset` is masked to 5 bits (x32) or 6 bits (x64). \
When `base` is a memory operand, the offset may be a full 32-bit signed integer, causing \
the effective address to be adjusted by `offset / operand-size` — this is wider than the \
register case and is sometimes exploited to test bits in arbitrary memory ranges. \
Only CF is modified; OF, SF, ZF, AF, PF are undefined. \
`bt` is the read-only member of the BT family (`bts`, `btr`, `btc` mutate the bit); \
when used with a memory operand and the `LOCK` prefix, the entire read-modify-write is \
atomic — enabling lock-free bit-flag manipulation in concurrent data structures.",
                educational_ru: "\
`bt base, offset` копирует бит на позиции `offset` в `base` в CF; `base` не изменяется. \
Для регистрового `base` смещение маскируется до 5 бит (x32) или 6 бит (x64). \
Для операнда в памяти смещение может быть полным 32-битным знаковым целым, что корректирует \
эффективный адрес на `offset / размер_операнда` — область шире регистрового случая, \
и это иногда используется для тестирования битов в произвольных диапазонах памяти. \
Изменяется только CF; OF, SF, ZF, AF, PF не определены. \
`bt` — только-чтение в семействе BT (`bts`, `btr`, `btc` изменяют бит); с операндом \
в памяти и префиксом `LOCK` операция чтение-модификация-запись атомарна, что позволяет \
использовать её в lock-free структурах данных.",
            },
        ),
    ),
    (
        "bts",
        entry_t(
            Category::BitOp,
            "Bit Test and Set — copy the selected bit into CF, then set it to 1.",
            "Проверить и установить бит — текущее значение в CF, затем выставить в 1.",
            super::HintTiers {
                compact_en: "Bit Test+Set: CF = old bit; bit → 1; atomic with LOCK prefix.",
                compact_ru: "Проверить+установить бит: CF = старое значение; бит → 1; атомарно с LOCK.",
                educational_en: "\
`bts base, offset` first copies the selected bit into CF (so its prior value is captured), \
then unconditionally sets that bit to 1 in `base`. \
CF after `bts` reflects the *old* bit value — JC after `bts` branches if the bit was \
already set, JNC if it was clear. \
Only CF is defined; other flags are undefined. \
With a memory operand and the `LOCK` prefix, the entire test-and-set is a single atomic \
operation, making `lock bts [mem], bit` the classic x86 spinlock-acquire primitive: \
if CF=0 after the instruction, the caller won the lock; if CF=1, retry. \
`bts` is measurably slower than a plain `or` when lock-free atomicity is not needed — \
prefer `or` for non-shared data.",
                educational_ru: "\
`bts base, offset` сначала копирует выбранный бит в CF (фиксирует прежнее значение), \
затем безусловно устанавливает этот бит в 1 в `base`. \
CF после `bts` отражает *старое* значение бита — JC ветвится если бит уже был установлен, \
JNC если был сброшен. \
Определён только CF; остальные флаги не определены. \
С операндом в памяти и префиксом `LOCK` операция тест-и-установка атомарна: \
`lock bts [mem], bit` — классический примитив захвата спинлока в x86: \
CF=0 после инструкции означает, что вызывающий захватил блокировку; CF=1 — повтор. \
`bts` заметно медленнее простого `or` когда lock-free атомарность не нужна — \
для несовместно используемых данных предпочтителен `or`.",
            },
        ),
    ),
    (
        "btr",
        entry_t(
            Category::BitOp,
            "Bit Test and Reset — copy the selected bit into CF, then clear it.",
            "Проверить и сбросить бит — текущее значение в CF, затем сбросить в 0.",
            super::HintTiers {
                compact_en: "Bit Test+Reset: CF = old bit; bit → 0; atomic with LOCK prefix.",
                compact_ru: "Проверить+сбросить бит: CF = старое значение; бит → 0; атомарно с LOCK.",
                educational_en: "\
`btr base, offset` copies the selected bit into CF, then clears that bit to 0 in `base`. \
CF reflects the *old* bit value — JC after `btr` means the bit was set before the \
instruction (and is now cleared); JNC means it was already clear. \
Only CF is defined; other flags are undefined. \
With a memory operand and the `LOCK` prefix, `lock btr [mem], bit` is the classic \
x86 spinlock-release primitive — it unconditionally clears the lock bit and reports \
(via CF) whether it was held. \
`btr` is the counterpart to `bts` for lock-free bit-flag operations in shared memory; \
use a plain `and` for non-shared, non-atomic bit clearing.",
                educational_ru: "\
`btr base, offset` копирует выбранный бит в CF, затем сбрасывает этот бит в 0 в `base`. \
CF отражает *старое* значение бита — JC после `btr` означает, что бит был установлен \
до инструкции (и теперь сброшен); JNC — что он уже был сброшен. \
Определён только CF; остальные флаги не определены. \
С операндом в памяти и префиксом `LOCK`, `lock btr [mem], bit` — классический примитив \
освобождения спинлока в x86: безусловно сбрасывает бит блокировки и сообщает (через CF), \
был ли он установлен. \
`btr` — аналог `bts` для lock-free операций с битовыми флагами в разделяемой памяти; \
для несовместного использования предпочтителен `and`.",
            },
        ),
    ),
    (
        "btc",
        entry_t(
            Category::BitOp,
            "Bit Test and Complement — copy the selected bit into CF, then invert it.",
            "Проверить и инвертировать бит — текущее значение в CF, затем инвертировать.",
            super::HintTiers {
                compact_en: "Bit Test+Complement: CF = old bit; bit flipped; atomic with LOCK.",
                compact_ru: "Проверить+инвертировать бит: CF = старое значение; бит инвертируется; атомарно с LOCK.",
                educational_en: "\
`btc base, offset` copies the selected bit into CF, then flips (complements) that bit \
in `base`. CF reflects the *old* value — if CF=1 after `btc`, the bit was set and is \
now cleared; if CF=0, it was clear and is now set. \
Only CF is defined; other flags are undefined. \
`btc` is less common than `bts`/`btr` in OS spinlock code, but appears in toggle-style \
bit operations and in obfuscated code where XOR-based scrambling is applied to individual \
bit positions. \
With a memory operand and `LOCK`, `lock btc [mem], bit` atomically flips a bit in shared \
memory — useful for generation-counter toggles and persistent toggle bits in lock-free \
algorithms.",
                educational_ru: "\
`btc base, offset` копирует выбранный бит в CF, затем инвертирует этот бит в `base`. \
CF отражает *старое* значение: CF=1 после `btc` означает, что бит был установлен и теперь \
сброшен; CF=0 — что был сброшен и теперь установлен. \
Определён только CF; остальные флаги не определены. \
`btc` реже встречается в spinlock-коде ОС, чем `bts`/`btr`, но используется в \
операциях переключения битов и в обфусцированном коде, где XOR-скремблирование \
применяется к отдельным битовым позициям. \
С операндом в памяти и `LOCK`, `lock btc [mem], bit` атомарно переключает бит в \
разделяемой памяти — полезно для счётчиков поколений и постоянных toggle-битов в \
lock-free алгоритмах.",
            },
        ),
    ),
    (
        "bsf",
        entry_t(
            Category::BitOp,
            "Bit Scan Forward — index of the lowest set bit. ZF=1 when source is zero (result undefined).",
            "Поиск младшего единичного бита (его индекс). ZF=1 если источник = 0 (результат не определён).",
            super::HintTiers {
                compact_en: "BSF: dst = index of lowest set bit; ZF=1 if src=0 (dst undefined).",
                compact_ru: "BSF: dst = индекс младшего единичного бита; ZF=1 если src=0 (dst не определён).",
                educational_en: "\
`bsf dst, src` scans `src` from bit 0 upward and writes the index of the first (lowest) \
set bit into `dst`. ZF is set if `src` is zero and cleared otherwise; when ZF=1 the \
value of `dst` is architecturally undefined (Intel SDM) — though on current hardware it \
is often left unchanged, DO NOT rely on that. \
Only ZF reflects the outcome; CF, OF, SF, AF, PF are all undefined. \
`bsf` is the predecessor of `tzcnt` (BMI1): `tzcnt` is faster on modern CPUs, returns \
the operand size when source is zero, and is well-defined for that case. \
Typical usage: `bsf eax, eax; jz .zero_case` — always guard with JZ before using `dst`. \
In Rust/C++, use `u32::trailing_zeros()` which emits `bsf` or `tzcnt` depending on \
target features.",
                educational_ru: "\
`bsf dst, src` сканирует `src` начиная с бита 0 и записывает индекс первого \
(младшего) единичного бита в `dst`. ZF устанавливается если `src` = 0, иначе сбрасывается; \
при ZF=1 значение `dst` архитектурно не определено (Intel SDM) — хотя на текущем железе \
оно часто не меняется, НЕ полагайтесь на это. \
Только ZF отражает результат; CF, OF, SF, AF, PF — не определены. \
`bsf` — предшественник `tzcnt` (BMI1): `tzcnt` быстрее на современных CPU, при нулевом \
источнике возвращает размер операнда и полностью определена для этого случая. \
Типичное использование: `bsf eax, eax; jz .zero_case` — всегда проверяйте JZ перед \
использованием `dst`. В Rust/C++ используйте `u32::trailing_zeros()`, которая \
компилируется в `bsf` или `tzcnt` в зависимости от целевых возможностей.",
            },
        ),
    ),
    (
        "bsr",
        entry_t(
            Category::BitOp,
            "Bit Scan Reverse — index of the highest set bit. ZF=1 when source is zero.",
            "Поиск старшего единичного бита (его индекс). ZF=1 если источник = 0.",
            super::HintTiers {
                compact_en: "BSR: dst = index of highest set bit; ZF=1 if src=0 (dst undefined).",
                compact_ru: "BSR: dst = индекс старшего единичного бита; ZF=1 если src=0 (dst не определён).",
                educational_en: "\
`bsr dst, src` scans `src` from the MSB downward and writes the index of the highest set \
bit into `dst`. ZF is set if `src` is zero; `dst` is undefined when ZF=1. \
Only ZF is defined; CF, OF, SF, AF, PF are undefined. \
`bsr` is closely related to floor-log2: `bsr eax, eax` computes ⌊log₂(eax)⌋ for \
non-zero values — widely used in power-of-two size calculations and alignment code. \
The modern BMI1 counterpart is `lzcnt`: `lzcnt` returns `operand-size - 1 - bsr` \
(leading zeros from MSB), is well-defined for src=0, and may be faster on AMD CPUs. \
To avoid undefined-result bugs, always check ZF (or use `lzcnt` which is always defined): \
`bsr eax, eax; jz .zero_case`.",
                educational_ru: "\
`bsr dst, src` сканирует `src` с MSB вниз и записывает индекс старшего единичного \
бита в `dst`. ZF устанавливается если `src` = 0; `dst` не определён при ZF=1. \
Определён только ZF; CF, OF, SF, AF, PF — не определены. \
`bsr` тесно связан с floor-log2: `bsr eax, eax` вычисляет ⌊log₂(eax)⌋ для ненулевых \
значений — широко используется в расчётах размеров степеней двойки и выравнивании. \
Современный аналог BMI1 — `lzcnt`: возвращает `размер_операнда - 1 - bsr` \
(ведущие нули от MSB), корректно определён при src=0, может быть быстрее на AMD CPU. \
Чтобы избежать ошибок с неопределённым результатом, всегда проверяйте ZF \
(или используйте `lzcnt`): `bsr eax, eax; jz .zero_case`.",
            },
        ),
    ),
    (
        "popcnt",
        entry_t(
            Category::BitOp,
            "Population count — number of bits set in source. Single-cycle on modern CPUs.",
            "Подсчёт единичных битов в источнике. Одноцикловая на современных CPU.",
            super::HintTiers {
                compact_en: "Count set bits (Hamming weight); requires CPUID SSE4.2 (POPCNT bit).",
                compact_ru: "Подсчёт единичных битов (вес Хэмминга); требует CPUID SSE4.2 (бит POPCNT).",
                educational_en: "\
`popcnt dst, src` counts the number of 1-bits in `src` (Hamming weight / population \
count) and writes the result to `dst`. ZF is set if the result is zero; CF, OF, SF, \
AF, PF are all cleared to 0. \
Requires CPUID feature bit: `POPCNT` (reported in ECX bit 23 after CPUID leaf 1). \
On Intel Nehalem and later, and AMD Phenom and later, `popcnt` executes in a single \
cycle (throughput 1, latency ~3 cycles). \
Fallback for targets without POPCNT: the classic Kernighan loop or lookup-table byte \
accumulation. \
Rust's `u64::count_ones()` emits `popcnt` when the target supports it; Clang and GCC \
do the same. \
Note: using SSE4.2 detection as a proxy for POPCNT support is incorrect — always check \
the dedicated POPCNT feature bit to avoid illegal-instruction faults on unusual CPUs.",
                educational_ru: "\
`popcnt dst, src` подсчитывает число единичных битов в `src` (вес Хэмминга) и записывает \
результат в `dst`. ZF устанавливается если результат равен нулю; CF, OF, SF, AF, PF \
сбрасываются в 0. \
Требует бит CPUID: `POPCNT` (ECX бит 23 при CPUID leaf 1). \
На Intel Nehalem и новее, AMD Phenom и новее — один цикл (пропускная способность 1, \
задержка ~3 цикла). \
Для целей без POPCNT: классический цикл Кернигана или таблица для байтов. \
`u64::count_ones()` в Rust генерирует `popcnt` при поддержке целевой платформой; \
Clang и GCC делают то же самое. \
Ошибочная проверка SSE4.2 вместо явного бита POPCNT может вызвать SIGILL на нестандартных CPU.",
            },
        ),
    ),
    (
        "lzcnt",
        entry_t(
            Category::BitOp,
            "Leading Zero count — number of zero bits before the highest set bit (BMI1).",
            "Число ведущих нулей до старшего единичного бита (BMI1).",
            super::HintTiers {
                compact_en: "Count leading zeros from MSB; src=0 → operand-size; requires LZCNT (ABM/BMI1).",
                compact_ru: "Число ведущих нулей с MSB; src=0 → размер_операнда; требует LZCNT (ABM/BMI1).",
                educational_en: "\
`lzcnt dst, src` counts the number of consecutive 0-bits from the most-significant bit \
down to the first set bit, writing the count into `dst`. When `src` is zero, the result \
equals the operand size (16, 32, or 64) — unlike `bsr` whose result is undefined for zero. \
CF=1 if `src` is zero (defined edge case); ZF=1 if result is zero (src had all bits set). \
Requires CPUID: LZCNT feature (ABM, reported in ECX bit 5 of CPUID leaf 0x80000001). \
`lzcnt` is the natural counterpart to `tzcnt` and together they replace `bsr`/`bsf` in \
BMI1-capable code, with the advantage of a fully defined zero-source behaviour. \
`operand-size - 1 - lzcnt(x)` recovers the `bsr` result; compilers emit `lzcnt` for \
`__builtin_clz` / `u32::leading_zeros()` on BMI1 targets.",
                educational_ru: "\
`lzcnt dst, src` подсчитывает число последовательных нулевых битов от MSB до первого \
единичного бита и записывает счётчик в `dst`. При `src` = 0 результат равен размеру \
операнда (16, 32 или 64) — в отличие от `bsr`, у которого результат при нуле не определён. \
CF=1 если `src` = 0; ZF=1 если результат = 0 (все биты `src` установлены). \
Требует CPUID: бит LZCNT (ABM, ECX бит 5 при CPUID leaf 0x80000001). \
`lzcnt` — естественная пара к `tzcnt`; вместе они заменяют `bsr`/`bsf` в BMI1-коде, \
обеспечивая корректное поведение при нулевом источнике. \
`размер_операнда - 1 - lzcnt(x)` воспроизводит результат `bsr`; компиляторы генерируют \
`lzcnt` для `__builtin_clz` / `u32::leading_zeros()` на BMI1-целях.",
            },
        ),
    ),
    (
        "tzcnt",
        entry_t(
            Category::BitOp,
            "Trailing Zero count — number of zero bits before the lowest set bit (BMI1).",
            "Число завершающих нулей до младшего единичного бита (BMI1).",
            super::HintTiers {
                compact_en: "Count trailing zeros from LSB; src=0 → operand-size; requires TZCNT (BMI1).",
                compact_ru: "Число завершающих нулей с LSB; src=0 → размер_операнда; требует TZCNT (BMI1).",
                educational_en: "\
`tzcnt dst, src` counts the number of consecutive 0-bits starting from bit 0 (LSB) up \
to the first set bit, writing the count to `dst`. When `src` is zero, the result equals \
the operand size (16, 32, or 64) — unlike `bsf` whose result is undefined for zero. \
CF=1 if `src` is zero; ZF=1 if result is zero (bit 0 of src was set). \
Requires CPUID: TZCNT (BMI1, reported in EBX bit 3 of CPUID leaf 7). \
On CPUs without TZCNT support, the encoding (`F3 0F BC`) falls back to executing as `bsf` \
(the REP prefix is ignored for BSF), giving *almost* identical results — except for \
src=0 where `bsf` leaves the destination undefined. \
`tzcnt` is the preferred replacement for `bsf` in modern code; it is faster on AMD CPUs. \
Rust's `u32::trailing_zeros()` emits `tzcnt` on BMI1 targets, `bsf` otherwise.",
                educational_ru: "\
`tzcnt dst, src` подсчитывает число последовательных нулей начиная с бита 0 (LSB) \
до первого единичного бита и записывает результат в `dst`. При `src` = 0 результат \
равен размеру операнда (16, 32 или 64) — в отличие от `bsf`, у которого результат \
при нуле не определён. \
CF=1 если `src` = 0; ZF=1 если результат = 0 (бит 0 `src` был установлен). \
Требует CPUID: TZCNT (BMI1, EBX бит 3 при CPUID leaf 7). \
На CPU без поддержки TZCNT кодировка (`F3 0F BC`) выполняется как `bsf` \
(префикс REP игнорируется для BSF), давая почти одинаковый результат — кроме src=0, \
где `bsf` оставляет dst неопределённым. \
`tzcnt` — предпочтительная замена `bsf` в современном коде; быстрее на AMD CPU. \
Rust's `u32::trailing_zeros()` генерирует `tzcnt` на BMI1-целях, иначе `bsf`.",
            },
        ),
    ),
    // ── Control flow — unconditional ─────────────────────────────────────
    (
        "jmp",
        entry_gt(
            Category::ControlFlow,
            "Unconditional jump. Target may be relative (immediate), register, or memory (indirect). Same encoding family in x32 and x64; near-jumps are RIP-relative in x64.",
            "Безусловный переход. Цель — относительный сдвиг, регистр или память (косвенно). Семейство кодировок общее для x32/x64; близкий переход в x64 — RIP-relative.",
            "Anti-disasm: `jmp short $+2` followed by garbage bytes — the disassembler walks into the garbage; a smart engine follows the jump and skips it. Pair with overlapping decoding for maximum confusion.",
            "Анти-disasm: `jmp short $+2`, а после — мусорные байты. Глупый дизассемблер уйдёт в мусор; умный пройдёт по переходу и пропустит. Часто с overlapping decoding для максимальной путаницы.",
            super::HintTiers {
                compact_en: "Unconditional branch; near (rel8/rel32), indirect (reg/mem), or far.",
                compact_ru: "Безусловный переход; ближний (rel8/rel32), косвенный (reg/mem) или дальний.",
                educational_en: "\
`jmp target` transfers control to `target` with no return address pushed. \
Encoding variants: `EB cb` (short, rel8, ±127 bytes), `E9 cd` (near, rel32, ±2 GB in x64), \
`FF /4` (near indirect via register or memory — the computed-goto case), `FF /5` (far \
indirect via m16:16/32/64). \
In x64 all near-jump targets are expressed as RIP-relative signed 32-bit offsets; there is \
no rel64 encoding, so a jump beyond ±2 GB requires an indirect form through a register. \
Compilers emit `jmp` for loop back-edges, tail-call optimisation (`jmp func` instead of \
`call func; ret`), and switch-table dispatch (`jmp [rax*8 + table]`). \
`jmp rax` (indirect register) is the compiler idiom for Rust/C++ vtable dispatch.",
                educational_ru: "\
`jmp target` передаёт управление в `target` без помещения адреса возврата на стек. \
Варианты кодировки: `EB cb` (короткий, rel8, ±127 байт), `E9 cd` (ближний, rel32, ±2 ГБ \
в x64), `FF /4` (косвенный ближний через регистр или память — computed-goto), \
`FF /5` (дальний косвенный через m16:16/32/64). \
В x64 все цели ближних переходов — RIP-relative знаковые 32-битные смещения; rel64 \
не существует, поэтому переход за пределы ±2 ГБ требует косвенной формы через регистр. \
Компиляторы генерируют `jmp` для обратных рёбер цикла, оптимизации хвостового вызова \
(`jmp func` вместо `call func; ret`) и диспетчеризации switch-таблицы \
(`jmp [rax*8 + table]`). \
`jmp rax` (косвенный через регистр) — компиляторная идиома для vtable-dispatch в Rust/C++.",
            },
            super::HintTiers {
                compact_en: "`jmp $+2` + garbage bytes = opaque predicate anti-disasm; follow the branch.",
                compact_ru: "`jmp $+2` + мусор = непрозрачный предикат анти-disasm; идите по переходу.",
                educational_en: "\
The `jmp short $+2` anti-disasm trick embeds a 2-byte short jump (`EB 00`) that skips \
exactly zero additional bytes — its only effect is to land at the byte immediately after \
the jump itself. \
A linear-sweep disassembler that does not follow the jump will decode the next byte (a \
garbage byte chosen to look like a valid but misleading opcode prefix) as the start of a \
new instruction, causing a cascade of misaligned decodes for many bytes afterward. \
Recursive-descent and symbolic-execution engines correctly follow the taken branch and \
ignore the dead bytes. \
Paired with overlapping encodings (where the jump lands *in the middle* of an apparent \
instruction), this forces tools to handle the full x86 decoding DAG rather than a simple \
linear sequence.",
                educational_ru: "\
Анти-disasm трюк `jmp short $+2` вставляет 2-байтный короткий переход (`EB 00`), \
пропускающий ровно ноль дополнительных байт — его единственный эффект в том, что он \
приземляется на байт сразу после самого перехода. \
Линейный дизассемблер, не следующий переходу, декодирует следующий байт (мусорный байт, \
выбранный так, чтобы выглядеть как валидный, но вводящий в заблуждение префикс опкода) \
как начало новой инструкции, вызывая каскад смещённых декодирований на многие байты вперёд. \
Движки рекурсивного спуска и символьного исполнения корректно следуют взятому переходу \
и игнорируют мёртвые байты. \
В паре с overlapping-кодировками (где переход приземляется *в середину* видимой \
инструкции) это заставляет инструменты обрабатывать полный DAG декодирования x86, \
а не простую линейную последовательность.",
            },
        ),
    ),
    (
        "call",
        entry_gt(
            Category::ControlFlow,
            "Call — push return address (EIP/RIP after this instruction), then jump to target. The callee must `ret` to come back. **x32**: 4-byte return address. **x64**: 8 bytes.",
            "Вызов — положить адрес возврата (EIP/RIP после этой инстр.) в стек и перейти. Возврат через `ret`. **x32**: 4 байта адрес. **x64**: 8.",
            "`call $+5` then `pop reg` is the classic position-independent get-IP idiom in x32 shellcode (x64 uses RIP-relative addressing instead — no need for the trick there).",
            "`call $+5` затем `pop reg` — классическая идиома получения IP в позиционно-независимом x32-шеллкоде (в x64 используется RIP-relative — этот трюк не нужен).",
            super::HintTiers {
                compact_en: "Push EIP/RIP then jump; 4-byte ret-addr x32, 8-byte x64.",
                compact_ru: "Положить EIP/RIP на стек, затем перейти; 4 байта x32, 8 байт x64.",
                educational_en: "\
`call target` atomically pushes the address of the *next* instruction (the return address, \
EIP+len in x32, RIP+len in x64) onto the stack and then jumps to `target`. \
In **x32** the return address is 4 bytes (`ESP -= 4; [ESP] = EIP_next`). \
In **x64** it is 8 bytes (`RSP -= 8; [RSP] = RIP_next`). \
Encoding variants mirror `jmp`: `E8 cd` (near direct, rel32), `FF /2` (near indirect \
through register or memory — used for function pointers and vtable dispatch), `9A` (far \
direct — obsolete in 64-bit). \
The Windows x64 ABI requires `RSP` to be 16-byte-aligned *at the point of the call* \
(i.e. `RSP % 16 == 8` on entry to the callee after the return address is pushed).",
                educational_ru: "\
`call target` атомарно помещает адрес *следующей* инструкции (адрес возврата, \
EIP+len в x32, RIP+len в x64) на стек, затем выполняет переход в `target`. \
В **x32** адрес возврата — 4 байта (`ESP -= 4; [ESP] = EIP_next`). \
В **x64** — 8 байт (`RSP -= 8; [RSP] = RIP_next`). \
Варианты кодировки повторяют `jmp`: `E8 cd` (ближний прямой, rel32), `FF /2` (ближний \
косвенный через регистр или память — для указателей на функции и vtable dispatch), \
`9A` (дальний прямой — устарел в 64-бит). \
Windows x64 ABI требует, чтобы `RSP` был выровнен по 16 байт *в момент вызова* \
(то есть `RSP % 16 == 8` при входе в вызываемую функцию после помещения адреса возврата).",
            },
            super::HintTiers {
                compact_en: "`call $+5; pop reg` = x32 get-IP idiom; x64 uses RIP-relative instead.",
                compact_ru: "`call $+5; pop reg` = идиома получения IP в x32; x64 использует RIP-relative.",
                educational_en: "\
In position-independent x32 shellcode the CPU has no direct way to read EIP. \
The trick: `call $+5` pushes the address of the byte immediately following the call \
(which is the byte of the `pop`) then jumps there — so `pop reg` retrieves EIP-of-the-pop \
from the stack, giving the code a concrete anchor to compute other addresses relative to. \
In x64 this trick is unnecessary because `lea rax, [rip + 0]` or `lea rax, [rip + offset]` \
directly expresses RIP-relative addressing; shellcode and PIC object files use it instead. \
The `call $+5; pop` byte sequence is therefore a strong x32 shellcode signature and should \
alert a reverse engineer that arbitrary-code-execution or self-modifying-code patterns follow.",
                educational_ru: "\
В позиционно-независимом x32-шеллкоде у CPU нет прямого способа прочитать EIP. \
Трюк: `call $+5` помещает на стек адрес байта сразу после call (который является байтом \
`pop`), затем прыгает туда — поэтому `pop reg` извлекает EIP-pop со стека, давая коду \
конкретный якорь для вычисления других адресов относительно него. \
В x64 этот трюк не нужен, так как `lea rax, [rip + 0]` или `lea rax, [rip + offset]` \
напрямую выражает RIP-relative адресацию; шеллкод и PIC-объектные файлы используют её. \
Последовательность байт `call $+5; pop` — сильная сигнатура x32-шеллкода и должна \
предупреждать аналитика, что далее следуют паттерны выполнения произвольного кода \
или самомодифицирующегося кода.",
            },
        ),
    ),
    (
        "ret",
        entry_gt(
            Category::ControlFlow,
            "Return — pop the return address into EIP/RIP. The optional immediate (`ret 16`) frees stack arguments after popping (stdcall convention in x32).",
            "Возврат — снять адрес возврата в EIP/RIP. Необязательный иммедиат (`ret 16`) освобождает аргументы со стека (stdcall в x32).",
            "ROP / JOP exploits chain `pop reg; ret` gadgets. In legitimate code `ret N` with non-zero N is a strong stdcall (x32) signature.",
            "ROP / JOP-эксплоиты цепляют гаджеты `pop reg; ret`. В легитимном коде `ret N` с N≠0 — сильная сигнатура stdcall (x32).",
            super::HintTiers {
                compact_en: "Pop [SP] → EIP/RIP; `ret N` adds N to SP after the pop (stdcall).",
                compact_ru: "Снять [SP] → EIP/RIP; `ret N` добавляет N к SP после снятия (stdcall).",
                educational_en: "\
`ret` (near) pops the return address from the stack into EIP (x32) or RIP (x64), then \
optionally adds an immediate `N` to the stack pointer to clean up caller-pushed arguments. \
In **x32** stdcall (`ret N`): `EIP = [ESP]; ESP += 4 + N`. \
In **x64** all Microsoft/System V calling conventions use `ret 0` because the caller \
owns stack cleanup (no callee-cleanup in x64 except for certain vararg edge cases). \
`ret 0` encodes as single byte `0xC3`; `ret N` (N > 0) encodes as `0xC2 imm16`. \
Intel CET's shadow stack stores a copy of the return address in a CPU-managed page; \
on return, `ret` compares [RSP] against the shadow-stack top and raises #CP on mismatch, \
defeating ROP unless the attacker controls the shadow stack too.",
                educational_ru: "\
`ret` (ближний) снимает адрес возврата со стека в EIP (x32) или RIP (x64), затем \
опционально добавляет иммедиат `N` к указателю стека для очистки аргументов, \
помещённых вызывающим. \
В **x32** stdcall (`ret N`): `EIP = [ESP]; ESP += 4 + N`. \
В **x64** все соглашения Microsoft/System V используют `ret 0`, так как очистка стека \
лежит на вызывающем (callee-cleanup в x64 отсутствует, кроме особых случаев vararg). \
`ret 0` кодируется одним байтом `0xC3`; `ret N` (N > 0) — `0xC2 imm16`. \
Теневой стек Intel CET хранит копию адреса возврата на CPU-управляемой странице; \
при возврате `ret` сравнивает [RSP] с вершиной теневого стека и вызывает #CP при \
несовпадении, нейтрализуя ROP, если только атакующий не контролирует теневой стек.",
            },
            super::HintTiers {
                compact_en: "`ret N` with N≠0 = stdcall x32 signature; bare `ret` = ROP gadget terminator.",
                compact_ru: "`ret N` при N≠0 = сигнатура stdcall x32; голый `ret` = терминатор ROP-гаджета.",
                educational_en: "\
Every `ret` instruction is a potential ROP gadget terminator: the attacker plants a crafted \
return address on the stack, and `ret` transfers control there unconditionally. \
A `pop reg; ret` gadget is the atomic building block of a ROP chain — it loads an \
attacker-controlled value into `reg` (pivoting one word from the fake stack frame) and \
then pivots to the next gadget address. \
`ret N` (stdcall) with a non-zero immediate is architecturally unusual in x64 Windows \
binaries; seeing it in a 64-bit DLL strongly suggests either hand-written asm, \
a mingw/wine artefact, or intentional obfuscation to confuse ABI-aware tools. \
Intel CET's `endbr64` + shadow-stack makes gadget chaining significantly harder but \
not impossible when attacker-controlled data can reach the shadow stack.",
                educational_ru: "\
Каждая инструкция `ret` — потенциальный терминатор ROP-гаджета: атакующий подкладывает \
фальшивый адрес возврата на стек, и `ret` безусловно передаёт управление туда. \
Гаджет `pop reg; ret` — атомарный строительный блок ROP-цепочки: он загружает \
контролируемое атакующим значение в `reg` (сдвигая одно слово из фейкового \
стекового фрейма), а затем переходит к адресу следующего гаджета. \
`ret N` (stdcall) с ненулевым иммедиатом архитектурно необычен в 64-битных Windows DLL; \
его наличие в 64-битной DLL — сильный сигнал ручного asm, mingw/wine-артефакта \
или намеренной обфускации для сбивания с толку ABI-aware инструментов. \
`endbr64` + теневой стек Intel CET значительно усложняют цепочку гаджетов, но не \
делают её невозможной, если атакующий может достичь теневого стека.",
            },
        ),
    ),
    (
        "retn",
        entry_t(
            Category::ControlFlow,
            "Near return (synonym for `ret` in 32/64-bit code).",
            "Ближний возврат (синоним `ret` в 32/64-битном коде).",
            super::HintTiers {
                compact_en: "Near return — pop RIP from stack; IDA/Ghidra spelling of `ret`.",
                compact_ru: "Ближний возврат — снять RIP со стека; написание IDA/Ghidra для `ret`.",
                educational_en: "\
`retn` is the IDA Pro / Ghidra disassembler spelling of the near-return instruction, \
identical in encoding to `ret` (`0xC3` or `0xC2 imm16`). \
In **x32**: `EIP = [ESP]; ESP += 4`. In **x64**: `RIP = [RSP]; RSP += 8`. \
The optional immediate (`retn N`) is the stdcall callee-cleanup byte count: \
`EIP = [ESP]; ESP += 4 + N`. \
Treat `retn` and `ret` identically for analysis — the name difference is purely \
a disassembler convention.",
                educational_ru: "\
`retn` — написание ближнего возврата в дизассемблерах IDA Pro / Ghidra, идентичное по \
кодировке (`0xC3` или `0xC2 imm16`) стандартной мнемонике `ret`. \
В **x32**: `EIP = [ESP]; ESP += 4`. В **x64**: `RIP = [RSP]; RSP += 8`. \
Опциональный иммедиат (`retn N`) — очистка стека по stdcall: `EIP = [ESP]; ESP += 4 + N`. \
Для анализа `retn` и `ret` эквивалентны — разница лишь в соглашении дизассемблера.",
            },
        ),
    ),
    (
        "retf",
        entry_t(
            Category::ControlFlow,
            "Far return — pops both EIP/RIP and CS. Almost never seen outside legacy 16-bit / kernel code or transitions between code segments.",
            "Дальний возврат — снимает EIP/RIP и CS. Почти не встречается вне 16-битного / ядерного кода или переходов между сегментами.",
            super::HintTiers {
                compact_en: "Far return — pop EIP/RIP then CS; crosses privilege/segment boundary.",
                compact_ru: "Дальний возврат — pop EIP/RIP и CS; пересекает границу привилегий.",
                educational_en: "\
`retf` pops two items from the stack: the return offset into EIP/RIP, then the segment \
selector into CS. In protected-mode x32 this also performs a CPL check — used for \
OS ring transitions (e.g. ring 0 to ring 3 on task return). \
In x64 segment registers are largely vestigial; `retf` appears mainly in hypervisor code, \
firmware, or deliberate obfuscation. \
`retf` in a user-mode x64 binary strongly suggests obfuscation or a hand-written shellcode stub.",
                educational_ru: "\
`retf` снимает со стека два значения: смещение возврата в EIP/RIP, затем селектор \
сегмента в CS. В защищённом режиме x32 дополнительно проверяет CPL — применяется при \
переходах привилегий ОС (например, ring 0 → ring 3). \
В x64 сегментные регистры рудиментарны; `retf` встречается главным образом в коде \
гипервизора, прошивке или намеренной обфускации. \
`retf` в user-mode x64-бинаре — признак обфускации или ручного шеллкода.",
            },
        ),
    ),
    (
        "iret",
        entry_t(
            Category::ControlFlow,
            "Interrupt return — pops EIP/RIP, CS, EFLAGS/RFLAGS (kernel-only; user-mode hits a #GP).",
            "Возврат из прерывания — снимает EIP/RIP, CS, EFLAGS/RFLAGS (только в ядре; в user mode — #GP).",
            super::HintTiers {
                compact_en: "Interrupt return — pop EIP/RIP, CS, EFLAGS/RFLAGS (ring 0 only).",
                compact_ru: "Возврат из прерывания — pop EIP/RIP, CS, EFLAGS/RFLAGS (ring 0).",
                educational_en: "\
`iret` (`iretd` in 32-bit, `iretq` in 64-bit) atomically pops EIP/RIP, then CS, then \
EFLAGS/RFLAGS from the kernel stack — the counterpart to the IDT entry push sequence. \
In x32 protected mode the CPU validates the new CS RPL for privilege transitions. \
In x64 (`iretq`) an additional RSP and SS are popped when returning to a less-privileged \
level, restoring the full inter-privilege frame. \
Executing `iret` in user mode raises #GP; its presence in user-land code signals \
obfuscation (it faults unless behind an SEH/signal handler that catches #GP).",
                educational_ru: "\
`iret` (`iretd` в 32-бит, `iretq` в 64-бит) атомарно снимает EIP/RIP, CS и EFLAGS/RFLAGS \
с ядерного стека — пара к последовательности push в точке входа IDT. \
В x32 (защищённый режим) CPU проверяет RPL нового CS для перехода привилегий. \
В x64 (`iretq`) при возврате на менее привилегированный уровень дополнительно снимаются \
RSP и SS, восстанавливая полный межуровневый фрейм. \
В user mode вызывает #GP; `iret` в пользовательском коде — признак обфускации.",
            },
        ),
    ),
    (
        "loop",
        entry_t(
            Category::ControlFlow,
            "Decrement ECX (x32) or RCX (x64), branch if non-zero. Slower than a manual `dec`/`jnz` pair on modern CPUs; rare in compiler output.",
            "Уменьшить ECX (x32) или RCX (x64), переход если ≠ 0. На современных CPU медленнее ручной пары `dec`/`jnz`; компиляторы используют редко.",
            super::HintTiers {
                compact_en: "Decrement ECX/RCX, branch if non-zero; legacy, prefer dec+jnz.",
                compact_ru: "Уменьшить ECX/RCX, переход если !=0; устаревшая, лучше dec+jnz.",
                educational_en: "\
`loop label` atomically decrements `ECX` (x32) or `RCX` (x64) and branches to `label` if \
the counter is non-zero; no flags are read or modified by the decrement. \
It encodes the classic `while (--count != 0)` pattern in a single byte (0xE2). \
On modern superscalar CPUs (Intel Core, AMD Zen) `loop` is microcode and carries a \
latency penalty of 5-7 cycles compared to `dec ecx; jnz label` (1+1 cycles) per \
Agner Fog's Instruction Tables. Clang and GCC never emit `loop`; it appears in \
hand-written assembly, legacy BIOS code, or obfuscated output exploiting its \
microcode path for timing side-channels.",
                educational_ru: "\
`loop label` атомарно уменьшает `ECX` (x32) или `RCX` (x64) и выполняет переход к \
`label`, если счётчик не равен нулю; флаги не читаются и не изменяются. \
Кодирует паттерн `while (--count != 0)` одним байтом (0xE2). \
На современных суперскалярных CPU (`Intel Core`, `AMD Zen`) `loop` реализована через \
микрокод с задержкой 5-7 циклов против `dec ecx; jnz label` (1+1 цикл) по таблицам \
Агнера Фога. Clang и GCC никогда не генерируют `loop`; встречается в рукописном \
ассемблере, BIOS-коде или обфусцированном выводе для атак по времени.",
            },
        ),
    ),
    (
        "loope",
        entry_t(
            Category::ControlFlow,
            "`loop` plus the ZF=1 condition — keep looping while ECX/RCX ≠ 0 AND ZF=1.",
            "`loop` + условие ZF=1 — продолжать пока ECX/RCX ≠ 0 И ZF=1.",
            super::HintTiers {
                compact_en: "Decrement ECX/RCX, branch if non-zero AND ZF=1 (equal).",
                compact_ru: "Уменьшить ECX/RCX, переход если !=0 И ZF=1 (равно).",
                educational_en: "\
`loope label` (Loop while Equal) decrements `ECX`/`RCX` and branches when the counter is \
non-zero AND ZF=1; either condition failing exits the loop. \
ZF=1 means the last flag-setting instruction detected equality, so `loope` implements \
`while (--n && last_cmp_was_equal)`. \
Like `loop`, it uses microcode and is significantly slower than \
`dec ecx; jz exit; jnz label` on modern Intel/AMD (Agner Fog). \
Compilers never emit `loope`; it appears in hand-crafted routines scanning a buffer \
while matching a condition and counting iterations simultaneously.",
                educational_ru: "\
`loope label` (Loop while Equal) уменьшает `ECX`/`RCX` и выполняет переход, если счётчик \
не равен нулю И ZF=1; невыполнение любого условия завершает цикл. \
ZF=1 означает, что последняя инструкция с влиянием на флаги нашла равенство, поэтому \
`loope` реализует `while (--n && last_cmp_was_equal)`. \
Как и `loop`, использует микрокод и значительно медленнее \
`dec ecx; jz exit; jnz label` (Агнер Фог). \
Компиляторы никогда не генерируют `loope`.",
            },
        ),
    ),
    (
        "loopne",
        entry_t(
            Category::ControlFlow,
            "`loop` plus the ZF=0 condition — keep looping while ECX/RCX ≠ 0 AND ZF=0.",
            "`loop` + условие ZF=0 — продолжать пока ECX/RCX ≠ 0 И ZF=0.",
            super::HintTiers {
                compact_en: "Decrement ECX/RCX, branch if non-zero AND ZF=0 (not equal).",
                compact_ru: "Уменьшить ECX/RCX, переход если !=0 И ZF=0 (не равно).",
                educational_en: "\
`loopne label` (Loop while Not Equal) decrements `ECX`/`RCX` and branches when the counter \
is non-zero AND ZF=0; exits as soon as the counter hits zero OR equality is detected (ZF=1). \
The classic use is scanning a buffer for a specific byte while capping iterations: \
`repne scas` is the prefix equivalent but `loopne` allows arbitrary body code. \
Same microcode latency penalty as `loop` (Agner Fog); `dec ecx; jne label` runs \
3-5x faster on current Intel/AMD. Compilers never emit `loopne`.",
                educational_ru: "\
`loopne label` (Loop while Not Equal) уменьшает `ECX`/`RCX` и выполняет переход, если \
счётчик не равен нулю И ZF=0; завершается, когда счётчик достигает нуля или ZF=1. \
Классическое применение — поиск байта в буфере с ограничением числа итераций; \
`repne scas` — префиксный аналог, но `loopne` допускает произвольный код в теле. \
Та же задержка микрокода, что у `loop` (Агнер Фог); `dec ecx; jne label` работает \
в 3-5 раз быстрее. Компиляторы никогда не генерируют `loopne`.",
            },
        ),
    ),
    // ── Conditional jumps (Jcc) ──────────────────────────────────────────
    (
        "je",
        entry_t(
            Category::ControlFlow,
            "Jump if Equal — taken when ZF=1 (the previous compare reported equality).",
            "Переход если равно — берётся при ZF=1 (предыдущее сравнение показало равенство).",
            super::HintTiers {
                compact_en: "Branch if ZF=1 (equal / zero result).",
                compact_ru: "Переход если ZF=1 (равно / нулевой результат).",
                educational_en: "\
`je label` (Jump if Equal) branches to `label` when ZF=1. ZF is set by `cmp`, `sub`, \
`test`, `and`, and any arithmetic instruction whose result is zero. \
In C/Rust `if (a == b)` compiles to `cmp a, b; je label` for the true branch. \
`je` is the exact synonym of `jz` — both encode as `74 cb` (short) or `0F 84 cd` (near); \
the assembler chooses the mnemonic based on context but the machine code is identical. \
`cmp reg, reg; je` always jumps because comparing a register to itself always yields ZF=1 — \
compilers exploit this as an unconditional short-jump when a 2-byte short form is needed.",
                educational_ru: "\
`je label` (Jump if Equal) выполняет переход в `label` при ZF=1. ZF устанавливается \
инструкциями `cmp`, `sub`, `test`, `and` и любой арифметической операцией с нулевым \
результатом. \
В C/Rust `if (a == b)` компилируется в `cmp a, b; je label` для истинной ветви. \
`je` — точный синоним `jz` — оба кодируются как `74 cb` (короткий) или `0F 84 cd` \
(ближний); ассемблер выбирает мнемонику по контексту, но машинный код идентичен. \
`cmp reg, reg; je` всегда выполняет переход, так как сравнение регистра с самим собой \
всегда даёт ZF=1 — компиляторы используют это как безусловный короткий переход, \
когда нужна 2-байтная форма.",
            },
        ),
    ),
    (
        "jz",
        entry_t(
            Category::ControlFlow,
            "Jump if Zero — synonym of `je` (ZF=1).",
            "Переход если ноль — синоним `je` (ZF=1).",
            super::HintTiers {
                compact_en: "Branch if ZF=1; synonym of je; same opcode 74/0F84.",
                compact_ru: "Переход если ZF=1; синоним je; тот же опкод 74/0F84.",
                educational_en: "\
`jz` is the assembler alias for `je` — both encode identically (`74 cb` short, `0F 84 cd` \
near). The mnemonic choice is stylistic: `jz` emphasises that the arithmetic result \
was zero, while `je` emphasises that a comparison found equality. \
After `dec ecx; jz done` (loop decrement then jump-if-zero), the branch fires when the \
counter reaches zero — the idiomatic counted-loop termination. \
After `test eax, eax; jz null_ptr` the branch fires when EAX is all-zeros — NULL pointer \
check pattern. Both uses of `jz` are common enough that a tool should display the mnemonic \
the disassembler chose rather than normalising to `je`.",
                educational_ru: "\
`jz` — ассемблерный псевдоним `je` — оба кодируются одинаково (`74 cb` короткий, \
`0F 84 cd` ближний). Выбор мнемоники стилистический: `jz` подчёркивает, что \
арифметический результат был нулевым, а `je` — что сравнение обнаружило равенство. \
После `dec ecx; jz done` (декремент счётчика, затем переход если ноль) переход \
срабатывает при достижении нуля — идиоматическое завершение счётного цикла. \
После `test eax, eax; jz null_ptr` переход срабатывает, когда EAX полностью нулевой — \
паттерн проверки NULL-указателя. Оба применения `jz` достаточно распространены, \
чтобы инструмент отображал мнемонику из дизассемблера, а не нормализовал к `je`.",
            },
        ),
    ),
    (
        "jne",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Equal — taken when ZF=0.",
            "Переход если не равно — берётся при ZF=0.",
            super::HintTiers {
                compact_en: "Branch if ZF=0 (not equal / non-zero result).",
                compact_ru: "Переход если ZF=0 (не равно / ненулевой результат).",
                educational_en: "\
`jne label` branches when ZF=0 — the previous operation did not produce a zero result \
and/or the compared values were unequal. Synonym of `jnz`. \
In C/Rust `if (a != b)` compiles to `cmp a, b; jne label`. \
Counted loops with a do-while structure compile to `dec ecx; jne loop_top` — the branch \
fires as long as the counter is non-zero, which is the tightest possible loop form \
(single taken branch, no wasted compare). \
`xor eax, eax; jne unreachable` is a compiler dead-branch pattern: XOR always sets ZF=1 \
so `jne` is statically never taken; optimisers may leave this as a hint to the CPU's \
branch predictor.",
                educational_ru: "\
`jne label` выполняет переход при ZF=0 — предыдущая операция не дала нулевого результата \
и/или сравниваемые значения оказались неравными. Синоним `jnz`. \
В C/Rust `if (a != b)` компилируется в `cmp a, b; jne label`. \
Счётные циклы с do-while структурой компилируются в `dec ecx; jne loop_top` — переход \
срабатывает, пока счётчик ненулевой; это теснейшая форма цикла \
(один взятый переход, без лишних сравнений). \
`xor eax, eax; jne unreachable` — паттерн мёртвой ветки: XOR всегда выставляет ZF=1, \
поэтому `jne` статически никогда не берётся; оптимизаторы могут оставлять это \
как подсказку предсказателю ветвей CPU.",
            },
        ),
    ),
    (
        "jnz",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Zero — synonym of `jne` (ZF=0).",
            "Переход если не ноль — синоним `jne` (ZF=0).",
            super::HintTiers {
                compact_en: "Branch if ZF=0; synonym of jne; opcode 75/0F85.",
                compact_ru: "Переход если ZF=0; синоним jne; опкод 75/0F85.",
                educational_en: "\
`jnz` is the alias for `jne`, chosen when the intent is to test for a non-zero value \
rather than inequality between two compared operands. \
The idiom `dec ecx; jnz loop_top` is the classic x86 counted loop: decrement, then \
keep looping while the counter is non-zero — functionally `while (--count != 0)`. \
After `and eax, mask; jnz bit_set`, the branch fires when at least one bit of the mask \
is set in EAX. \
Protectors use `jnz` to implement computed, flag-dependent branches whose condition is \
set by obfuscated arithmetic, forcing a symbolic-execution engine to track flag state \
through many instructions to determine which branch is statically taken.",
                educational_ru: "\
`jnz` — псевдоним `jne`, выбираемый когда намерение — проверить ненулевое значение, \
а не неравенство двух сравниваемых операндов. \
Идиома `dec ecx; jnz loop_top` — классический x86 счётный цикл: декрементировать, \
затем продолжать, пока счётчик ненулевой — функционально `while (--count != 0)`. \
После `and eax, mask; jnz bit_set` переход срабатывает, когда хотя бы один бит маски \
установлен в EAX. \
Протекторы используют `jnz` для вычисляемых флаго-зависимых ветвей, условие которых \
устанавливается обфусцированной арифметикой, вынуждая движок символьного исполнения \
отслеживать состояние флагов через множество инструкций для определения \
статически взятой ветви.",
            },
        ),
    ),
    (
        "jl",
        entry_t(
            Category::ControlFlow,
            "Jump if Less (signed) — taken when SF≠OF.",
            "Переход если меньше (знаковое) — при SF≠OF.",
            super::HintTiers {
                compact_en: "Signed branch if SF≠OF (src < dst after signed cmp).",
                compact_ru: "Знаковый переход если SF≠OF (src < dst после знакового cmp).",
                educational_en: "\
`jl` (Jump if Less, signed) branches when SF≠OF — the signed subtraction in the preceding \
`cmp` yielded a result whose sign bit differs from the overflow flag, meaning the \
mathematically correct signed result was negative. \
In C `if (a < b)` with signed integers compiles to `cmp a, b; jl label`. \
The SF≠OF condition correctly handles both the overflow and non-overflow cases: \
if no overflow (OF=0), SF=1 means the result is negative (a < b); \
if overflow (OF=1), SF=0 means the result wrapped positive but the true result is negative. \
Synonym: `jnge` (Jump if Not Greater or Equal). Use `jb` for *unsigned* less-than instead.",
                educational_ru: "\
`jl` (Jump if Less, знаковое) выполняет переход при SF≠OF — знаковое вычитание в предшествующем \
`cmp` дало результат, у которого бит знака отличается от флага переполнения, что означает: \
математически верный знаковый результат отрицателен. \
В C `if (a < b)` со знаковыми целыми компилируется в `cmp a, b; jl label`. \
Условие SF≠OF корректно обрабатывает оба случая — переполнения и без: \
без переполнения (OF=0) SF=1 означает отрицательный результат (a < b); \
с переполнением (OF=1) SF=0 означает обёрнутый положительный результат, но \
истинный результат отрицателен. \
Синоним: `jnge`. Для *беззнакового* «меньше» используйте `jb`.",
            },
        ),
    ),
    (
        "jnge",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Greater-or-Equal (signed) — synonym of `jl` (SF≠OF).",
            "Переход если НЕ больше-или-равно (знаковое) — синоним `jl` (SF≠OF).",
            super::HintTiers {
                compact_en: "Jump if SF≠OF (signed less-than); alias for jl.",
                compact_ru: "Переход если SF!=OF (знаковое меньше); псевдоним jl.",
                educational_en: "\
`jnge` (Jump if Not Greater or Equal, signed) branches when SF!=OF — the signed subtraction \
result has mismatched sign and overflow flags, meaning the left operand was strictly less. \
It is the exact bytecode synonym of `jl`; assemblers emit identical machine code for both. \
In C `if (a < b)` with signed `int` compiles to `cmp a, b; jl` (or `jnge`). \
The signed vs unsigned distinction is critical: `jl`/`jnge` (SF!=OF) vs `jb` (CF=1). \
Mixing them on unsigned values or pointer comparisons is undefined behaviour in C.",
                educational_ru: "\
`jnge` (Jump if Not Greater or Equal, знаковое) выполняет переход при SF!=OF — \
знаковое вычитание дало несогласованные флаги знака и переполнения, то есть левый \
операнд строго меньше правого. \
Точный синоним `jl` на уровне байткода; ассемблеры генерируют идентичный машинный код. \
В C `if (a < b)` со знаковым `int` компилируется в `cmp a, b; jl` (или `jnge`). \
Важно различать знаковые и беззнаковые: `jl`/`jnge` (SF!=OF) против `jb` (CF=1).",
            },
        ),
    ),
    (
        "jle",
        entry_t(
            Category::ControlFlow,
            "Jump if Less-or-Equal (signed) — taken when ZF=1 OR SF≠OF.",
            "Переход если меньше-или-равно (знаковое) — при ZF=1 ИЛИ SF≠OF.",
            super::HintTiers {
                compact_en: "Jump if ZF=1 OR SF!=OF (signed <=).",
                compact_ru: "Переход если ZF=1 ИЛИ SF!=OF (знаковое <=).",
                educational_en: "\
`jle` (Jump if Less or Equal, signed) branches when ZF=1 OR SF!=OF — either the values \
were equal (ZF=1) or the signed comparison found strictly less (SF!=OF). \
In C `if (a <= b)` with signed integers compiles to `cmp a, b; jle label`. \
Synonym: `jng`. The unsigned counterpart is `jbe` (CF=1 OR ZF=1). \
The signed vs unsigned distinction matters: `jle` (SF!=OF or ZF) vs `jbe` (CF or ZF). \
Using `jle` on unsigned loop counters is undefined behaviour in C and a source of \
off-by-one or infinite-loop bugs.",
                educational_ru: "\
`jle` (Jump if Less or Equal, знаковое) выполняет переход при ZF=1 ИЛИ SF!=OF — \
либо значения равны (ZF=1), либо знаковое сравнение показало «меньше» (SF!=OF). \
В C `if (a <= b)` со знаковыми целыми компилируется в `cmp a, b; jle label`. \
Синоним: `jng`. Беззнаковый аналог — `jbe` (CF=1 ИЛИ ZF=1). \
Знаковое/беззнаковое различие критично: `jle` (SF!=OF или ZF) против `jbe` (CF или ZF). \
Использование `jle` для беззнаковых счётчиков — UB в C и источник ошибок.",
            },
        ),
    ),
    (
        "jng",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Greater (signed) — synonym of `jle`.",
            "Переход если НЕ больше (знаковое) — синоним `jle`.",
            super::HintTiers {
                compact_en: "Jump if ZF=1 OR SF!=OF (signed <=); alias for jle.",
                compact_ru: "Переход если ZF=1 ИЛИ SF!=OF (знаковое <=); псевдоним jle.",
                educational_en: "\
`jng` (Jump if Not Greater, signed) is the bytecode synonym of `jle`; both encode as the \
same opcode and branch when ZF=1 OR SF!=OF. \
In C `if (!(a > b))` i.e. `if (a <= b)` with signed integers. \
Mnemonic choice: `jng` emphasises absence of 'greater'; `jle` emphasises 'less or equal'. \
Signed/unsigned pairing: `jng`/`jle` (signed) vs `jna`/`jbe` (unsigned).",
                educational_ru: "\
`jng` (Jump if Not Greater, знаковое) — точный синоним `jle` на уровне байткода; \
оба выполняют переход при ZF=1 ИЛИ SF!=OF. \
В C соответствует `if (!(a > b))`, то есть `if (a <= b)` для знаковых целых. \
Выбор мнемоники: `jng` подчёркивает отсутствие «больше»; `jle` — наличие «<=». \
Пара: `jng`/`jle` (знаковое) против `jna`/`jbe` (беззнаковое).",
            },
        ),
    ),
    (
        "jg",
        entry_t(
            Category::ControlFlow,
            "Jump if Greater (signed) — taken when ZF=0 AND SF=OF.",
            "Переход если больше (знаковое) — при ZF=0 И SF=OF.",
            super::HintTiers {
                compact_en: "Signed branch if ZF=0 AND SF=OF (strictly greater, signed).",
                compact_ru: "Знаковый переход если ZF=0 И SF=OF (строго больше, знаковое).",
                educational_en: "\
`jg` (Jump if Greater, signed) branches when ZF=0 AND SF=OF — the values were not equal \
(ZF=0) and the signed subtraction's result was non-negative without overflow error. \
In C `if (a > b)` with signed integers compiles to `cmp a, b; jg label`. \
The ZF=0 requirement distinguishes \"greater\" from \"greater or equal\" — without it, \
equality would also satisfy SF=OF. \
Synonym: `jnle` (Jump if Not Less or Equal). The unsigned counterpart is `ja`. \
On modern CPUs the condition `ZF=0 AND SF=OF` is evaluated in a single cycle by the \
branch unit reading the flag register, with no additional latency over a simple ZF test.",
                educational_ru: "\
`jg` (Jump if Greater, знаковое) выполняет переход при ZF=0 И SF=OF — значения не равны \
(ZF=0) и результат знакового вычитания неотрицателен без ошибки переполнения. \
В C `if (a > b)` со знаковыми целыми компилируется в `cmp a, b; jg label`. \
Требование ZF=0 отличает «больше» от «больше или равно» — без него равенство \
тоже удовлетворяло бы условию SF=OF. \
Синоним: `jnle`. Беззнаковый аналог — `ja`. \
На современных CPU условие `ZF=0 И SF=OF` вычисляется за один цикл блоком ветвлений, \
считывающим регистр флагов, без дополнительной задержки по сравнению с простой \
проверкой ZF.",
            },
        ),
    ),
    (
        "jnle",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Less-or-Equal (signed) — synonym of `jg`.",
            "Переход если НЕ меньше-или-равно (знаковое) — синоним `jg`.",
            super::HintTiers {
                compact_en: "Jump if ZF=0 AND SF=OF (signed strictly greater); alias for jg.",
                compact_ru: "Переход если ZF=0 И SF=OF (знаковое строго больше); псевдоним jg.",
                educational_en: "\
`jnle` (Jump if Not Less or Equal, signed) is the bytecode synonym of `jg`; both branch \
when ZF=0 AND SF=OF — neither equal nor less-than in signed arithmetic. \
In C `if (!(a <= b))` i.e. `if (a > b)` with signed integers. \
ZF=0 rules out equality; SF=OF rules out signed less-than. \
Signed/unsigned pairing: `jnle`/`jg` (signed) vs `jnbe`/`ja` (unsigned).",
                educational_ru: "\
`jnle` (Jump if Not Less or Equal, знаковое) — синоним `jg`; оба выполняют переход \
при ZF=0 И SF=OF — нет ни равенства, ни знакового «меньше». \
В C: `if (!(a <= b))`, то есть `if (a > b)` для знаковых целых. \
ZF=0 исключает равенство; SF=OF исключает «меньше». \
Пара: `jnle`/`jg` (знаковое) против `jnbe`/`ja` (беззнаковое).",
            },
        ),
    ),
    (
        "jge",
        entry_t(
            Category::ControlFlow,
            "Jump if Greater-or-Equal (signed) — taken when SF=OF.",
            "Переход если больше-или-равно (знаковое) — при SF=OF.",
            super::HintTiers {
                compact_en: "Jump if SF=OF (signed >=, no signed underflow).",
                compact_ru: "Переход если SF=OF (знаковое >=).",
                educational_en: "\
`jge` (Jump if Greater or Equal, signed) branches when SF=OF — sign flag equals overflow \
flag, meaning no signed underflow occurred relative to the right operand. \
In C `if (a >= b)` with signed integers compiles to `cmp a, b; jge label`. \
Synonym: `jnl`. The unsigned counterpart is `jae` (CF=0). \
Critical distinction: `jge` (SF=OF, signed) vs `jae` (CF=0, unsigned). A common mistake \
is using `jge` on unsigned loop counters near UINT_MAX, causing the condition to fire when \
it should not because SF and OF are misinterpreted on unsigned values.",
                educational_ru: "\
`jge` (Jump if Greater or Equal, знаковое) выполняет переход при SF=OF — флаг знака \
равен флагу переполнения, то есть относительно правого операнда нет знакового занижения. \
В C `if (a >= b)` со знаковыми целыми компилируется в `cmp a, b; jge label`. \
Синоним: `jnl`. Беззнаковый аналог — `jae` (CF=0). \
Важное различие: `jge` (SF=OF, знаковое) против `jae` (CF=0, беззнаковое). \
Типичная ошибка — использование `jge` для беззнаковых счётчиков вблизи UINT_MAX.",
            },
        ),
    ),
    (
        "jnl",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Less (signed) — synonym of `jge` (SF=OF).",
            "Переход если НЕ меньше (знаковое) — синоним `jge` (SF=OF).",
            super::HintTiers {
                compact_en: "Jump if SF=OF (signed >=); alias for jge.",
                compact_ru: "Переход если SF=OF (знаковое >=); псевдоним jge.",
                educational_en: "\
`jnl` (Jump if Not Less, signed) is the bytecode synonym of `jge`; both branch when SF=OF. \
In C `if (!(a < b))` i.e. `if (a >= b)` with signed integers. \
The mnemonic `jnl` emphasises absence of 'less'; `jge` emphasises 'greater or equal'. \
Signed/unsigned pairing: `jnl`/`jge` (SF=OF, signed) vs `jnb`/`jae` (CF=0, unsigned).",
                educational_ru: "\
`jnl` (Jump if Not Less, знаковое) — синоним `jge`; оба выполняют переход при SF=OF. \
В C: `if (!(a < b))`, то есть `if (a >= b)` для знаковых целых. \
Мнемоника `jnl` подчёркивает отсутствие «меньше»; `jge` — наличие «>=». \
Пара: `jnl`/`jge` (SF=OF, знаковое) против `jnb`/`jae` (CF=0, беззнаковое).",
            },
        ),
    ),
    (
        "jb",
        entry_t(
            Category::ControlFlow,
            "Jump if Below (unsigned) — taken when CF=1.",
            "Переход если меньше (беззнаковое) — при CF=1.",
            super::HintTiers {
                compact_en: "Unsigned branch if CF=1 (borrow from subtraction, unsigned less-than).",
                compact_ru: "Беззнаковый переход если CF=1 (заём из вычитания, беззнаковое меньше).",
                educational_en: "\
`jb` (Jump if Below, unsigned) branches when CF=1 — the preceding unsigned subtraction \
(from `cmp` or `sub`) produced a borrow, meaning the destination was less than the source \
in unsigned arithmetic. \
In C `if ((unsigned)a < (unsigned)b)` compiles to `cmp a, b; jb label`. \
Synonyms: `jc` (Jump if Carry) and `jnae` (Jump if Not Above or Equal). \
`jb` is common in bounds-checking code: `cmp index, array_len; jb in_bounds`. \
After a `sub` that intends wrap-around (e.g. computing distance between addresses), CF=1 \
signals that the result wrapped, which `jb` detects without needing a sign check.",
                educational_ru: "\
`jb` (Jump if Below, беззнаковое) выполняет переход при CF=1 — предшествующее \
беззнаковое вычитание (от `cmp` или `sub`) породило заём, то есть приёмник был меньше \
источника в беззнаковой арифметике. \
В C `if ((unsigned)a < (unsigned)b)` компилируется в `cmp a, b; jb label`. \
Синонимы: `jc` (Jump if Carry) и `jnae`. \
`jb` часто встречается в коде проверки границ: `cmp index, array_len; jb in_bounds`. \
После `sub`, подразумевающего оборачивание (например, вычисление расстояния между \
адресами), CF=1 сигнализирует об оборачивании результата, что `jb` обнаруживает \
без проверки знака.",
            },
        ),
    ),
    (
        "jc",
        entry_t(
            Category::ControlFlow,
            "Jump if Carry — synonym of `jb` (CF=1).",
            "Переход если CF=1 — синоним `jb`.",
            super::HintTiers {
                compact_en: "Jump if CF=1 (carry/borrow); alias for jb.",
                compact_ru: "Переход если CF=1 (перенос/заём); псевдоним jb.",
                educational_en: "\
`jc` (Jump if Carry) branches when CF=1, identical in encoding to `jb` and `jnae`. \
CF=1 after `cmp`/`sub` means unsigned borrow (left < right unsigned); after `add` it \
means unsigned overflow (carry out of MSB). \
In hardware code, `jc` is used after `add` to detect unsigned overflow: \
`add eax, ebx; jc overflow`. \
The signed/unsigned distinction: `jc`/`jb` (CF=1, unsigned borrow) vs `jo` (OF=1, signed overflow). \
Compilers generating unsigned comparisons typically emit `jb` for readability.",
                educational_ru: "\
`jc` (Jump if Carry) выполняет переход при CF=1, кодируется идентично `jb` и `jnae`. \
CF=1 после `cmp`/`sub` означает беззнаковый заём (левый < правый); \
после `add` — беззнаковое переполнение (перенос из старшего бита). \
В низкоуровневом коде: `add eax, ebx; jc overflow`. \
Различие: `jc`/`jb` (CF=1, беззнаковый заём) против `jo` (OF=1, знаковое переполнение). \
Компиляторы обычно генерируют `jb`.",
            },
        ),
    ),
    (
        "jnae",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Above-or-Equal (unsigned) — synonym of `jb` (CF=1).",
            "Переход если НЕ больше-или-равно (беззнаковое) — синоним `jb` (CF=1).",
            super::HintTiers {
                compact_en: "Jump if CF=1 (unsigned <); alias for jb.",
                compact_ru: "Переход если CF=1 (беззнаковое <); псевдоним jb.",
                educational_en: "\
`jnae` (Jump if Not Above or Equal, unsigned) is a bytecode synonym of `jb` and `jc`, \
all branching when CF=1. \
In C `if ((unsigned)a < (unsigned)b)`. \
Signed/unsigned distinction: `jnae`/`jb` (CF=1, unsigned) vs `jnge`/`jl` (SF!=OF, signed). \
Mixing these on integer comparisons is a classic bug: an unsigned index compared with \
`jnge` instead of `jnae` treats high values as negative and breaks bounds checking.",
                educational_ru: "\
`jnae` (Jump if Not Above or Equal, беззнаковое) — синоним `jb` и `jc`; \
все выполняют переход при CF=1. \
В C: `if ((unsigned)a < (unsigned)b)`. \
Знаковое/беззнаковое: `jnae`/`jb` (CF=1, беззнаковое) против `jnge`/`jl` (SF!=OF, знаковое). \
Путаница — классический баг: беззнаковый индекс через `jnge` трактует большие значения \
как отрицательные и ломает проверку границ.",
            },
        ),
    ),
    (
        "jbe",
        entry_t(
            Category::ControlFlow,
            "Jump if Below-or-Equal (unsigned) — taken when CF=1 OR ZF=1.",
            "Переход если меньше-или-равно (беззнаковое) — при CF=1 ИЛИ ZF=1.",
            super::HintTiers {
                compact_en: "Unsigned branch if CF=1 OR ZF=1 (below or equal, unsigned).",
                compact_ru: "Беззнаковый переход если CF=1 ИЛИ ZF=1 (не больше, беззнаковое).",
                educational_en: "\
`jbe` (Jump if Below or Equal, unsigned) branches when CF=1 OR ZF=1 — the unsigned \
comparison found the source either smaller than or equal to the destination. \
In C `if ((unsigned)a <= (unsigned)b)` compiles to `cmp a, b; jbe label`. \
Synonym: `jna` (Jump if Not Above). \
`jbe` appears in range checks where zero is included: `cmp index, last_valid; jbe ok`. \
The OR of two flags is evaluated atomically by the branch unit; there is no branching \
on each flag individually. The condition is equivalent to `!(CF==0 && ZF==0)` which is \
the inverse of `ja`.",
                educational_ru: "\
`jbe` (Jump if Below or Equal, беззнаковое) выполняет переход при CF=1 ИЛИ ZF=1 — \
беззнаковое сравнение показало, что источник меньше или равен приёмнику. \
В C `if ((unsigned)a <= (unsigned)b)` компилируется в `cmp a, b; jbe label`. \
Синоним: `jna`. \
`jbe` встречается в проверках диапазона, где ноль включён: `cmp index, last_valid; jbe ok`. \
Логическое ИЛИ двух флагов вычисляется атомарно блоком ветвлений — ветвления по каждому \
флагу отдельно нет. Условие эквивалентно `!(CF==0 && ZF==0)`, что является инверсией `ja`.",
            },
        ),
    ),
    (
        "jna",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Above (unsigned) — synonym of `jbe`.",
            "Переход если НЕ больше (беззнаковое) — синоним `jbe`.",
            super::HintTiers {
                compact_en: "Jump if CF=1 OR ZF=1 (unsigned <=); alias for jbe.",
                compact_ru: "Переход если CF=1 ИЛИ ZF=1 (беззнаковое <=); псевдоним jbe.",
                educational_en: "\
`jna` (Jump if Not Above, unsigned) is the bytecode synonym of `jbe`; both branch when \
CF=1 OR ZF=1 — either below or equal in unsigned arithmetic. \
In C `if ((unsigned)a <= (unsigned)b)`. \
Mnemonic: `jna` emphasises absence of 'above'; `jbe` emphasises 'below or equal'. \
Signed/unsigned pairing: `jna`/`jbe` (unsigned) vs `jng`/`jle` (signed).",
                educational_ru: "\
`jna` (Jump if Not Above, беззнаковое) — синоним `jbe`; оба выполняют переход \
при CF=1 ИЛИ ZF=1 — беззнаково ниже или равно. \
В C: `if ((unsigned)a <= (unsigned)b)`. \
Мнемоника: `jna` — отсутствие «выше»; `jbe` — «ниже или равно». \
Пара: `jna`/`jbe` (беззнаковое) против `jng`/`jle` (знаковое).",
            },
        ),
    ),
    (
        "ja",
        entry_t(
            Category::ControlFlow,
            "Jump if Above (unsigned) — taken when CF=0 AND ZF=0.",
            "Переход если больше (беззнаковое) — при CF=0 И ZF=0.",
            super::HintTiers {
                compact_en: "Unsigned branch if CF=0 AND ZF=0 (strictly above, unsigned).",
                compact_ru: "Беззнаковый переход если CF=0 И ZF=0 (строго больше, беззнаковое).",
                educational_en: "\
`ja` (Jump if Above, unsigned) branches when CF=0 AND ZF=0 — no unsigned borrow and no \
equality, meaning the destination was strictly greater than the source unsigned. \
In C `if ((unsigned)a > (unsigned)b)` compiles to `cmp a, b; ja label`. \
Synonym: `jnbe` (Jump if Not Below or Equal). The signed counterpart is `jg`. \
`ja` is commonly used in switch-table range guards: `cmp eax, MAX_CASE; ja default_label` \
fast-exits to the default handler when the index is out of range, \
with the array dispatch following immediately.",
                educational_ru: "\
`ja` (Jump if Above, беззнаковое) выполняет переход при CF=0 И ZF=0 — беззнакового \
заёма нет и равенства нет, то есть приёмник строго больше источника беззнаково. \
В C `if ((unsigned)a > (unsigned)b)` компилируется в `cmp a, b; ja label`. \
Синоним: `jnbe`. Знаковый аналог — `jg`. \
`ja` часто используется в охранных условиях диапазона switch-таблиц: \
`cmp eax, MAX_CASE; ja default_label` быстро переходит к обработчику default, \
когда индекс вне диапазона, а диспетчеризация по массиву следует сразу за ним.",
            },
        ),
    ),
    (
        "jnbe",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Below-or-Equal (unsigned) — synonym of `ja`.",
            "Переход если НЕ меньше-или-равно (беззнаковое) — синоним `ja`.",
            super::HintTiers {
                compact_en: "Jump if CF=0 AND ZF=0 (unsigned strictly above); alias for ja.",
                compact_ru: "Переход если CF=0 И ZF=0 (беззнаковое строго выше); псевдоним ja.",
                educational_en: "\
`jnbe` (Jump if Not Below or Equal, unsigned) is the bytecode synonym of `ja`; both branch \
when CF=0 AND ZF=0 — no unsigned borrow and no equality, meaning strictly above. \
In C `if ((unsigned)a > (unsigned)b)`. \
The dual-flag condition (CF=0 AND ZF=0) distinguishes 'strictly above' from \
'above or equal' (CF=0 alone). \
Signed/unsigned pairing: `jnbe`/`ja` (unsigned) vs `jnle`/`jg` (signed).",
                educational_ru: "\
`jnbe` (Jump if Not Below or Equal, беззнаковое) — синоним `ja`; оба выполняют \
переход при CF=0 И ZF=0 — нет беззнакового заёма и нет равенства. \
В C: `if ((unsigned)a > (unsigned)b)`. \
Двойное условие (CF=0 И ZF=0) отличает «строго выше» от «выше или равно» (только CF=0). \
Пара: `jnbe`/`ja` (беззнаковое) против `jnle`/`jg` (знаковое).",
            },
        ),
    ),
    (
        "jae",
        entry_t(
            Category::ControlFlow,
            "Jump if Above-or-Equal (unsigned) — taken when CF=0.",
            "Переход если больше-или-равно (беззнаковое) — при CF=0.",
            super::HintTiers {
                compact_en: "Unsigned branch if CF=0 (no borrow; above or equal).",
                compact_ru: "Беззнаковый переход если CF=0 (нет заёма; не ниже).",
                educational_en: "\
`jae` (Jump if Above or Equal, unsigned) branches when CF=0 — the unsigned subtraction \
produced no borrow, meaning the destination was greater than or equal to the source. \
In C `if ((unsigned)a >= (unsigned)b)` compiles to `cmp a, b; jae label`. \
Synonyms: `jnb` (Jump if Not Below) and `jnc` (Jump if No Carry). \
The carry-flag-only condition makes `jae` particularly efficient: CF is the simplest \
flag to test. \
`jae` guards the non-wrapping path in modular arithmetic checks and appears in \
subtract-then-branch patterns: `sub eax, THRESHOLD; jae above_or_at_threshold` — \
if no borrow, the original value was >= THRESHOLD.",
                educational_ru: "\
`jae` (Jump if Above or Equal, беззнаковое) выполняет переход при CF=0 — беззнаковое \
вычитание не породило заёма, то есть приёмник больше или равен источнику. \
В C `if ((unsigned)a >= (unsigned)b)` компилируется в `cmp a, b; jae label`. \
Синонимы: `jnb` и `jnc` (Jump if No Carry). \
Условие только по CF делает `jae` особенно эффективным: CF — простейший флаг для \
проверки. \
`jae` охраняет невращаемый путь в проверках модульной арифметики и встречается в \
паттерне вычесть-затем-ветвить: `sub eax, THRESHOLD; jae above_or_at_threshold` — \
если заёма нет, исходное значение было >= THRESHOLD.",
            },
        ),
    ),
    (
        "jnc",
        entry_t(
            Category::ControlFlow,
            "Jump if No Carry — synonym of `jae` (CF=0).",
            "Переход если CF=0 — синоним `jae`.",
            super::HintTiers {
                compact_en: "Jump if CF=0 (no carry/borrow); alias for jae.",
                compact_ru: "Переход если CF=0 (нет переноса/заёма); псевдоним jae.",
                educational_en: "\
`jnc` (Jump if No Carry) branches when CF=0, identical in encoding to `jae` and `jnb`. \
After `sub`/`cmp`, CF=0 means no unsigned borrow (left >= right unsigned); after `add` \
it means no unsigned overflow. \
In hardware code, `jnc` is used after `add` to skip an overflow handler: \
`add eax, ebx; jnc ok`. \
Compilers generating unsigned comparisons typically emit `jae` for readability; \
`jnc` is more common in hand-written low-level code where carry semantics are primary.",
                educational_ru: "\
`jnc` (Jump if No Carry) выполняет переход при CF=0, кодируется идентично `jae` и `jnb`. \
После `sub`/`cmp`, CF=0 — нет беззнакового заёма; после `add` — нет беззнакового переполнения. \
В низкоуровневом коде: `add eax, ebx; jnc ok`. \
Компиляторы обычно генерируют `jae`; `jnc` чаще в рукописном коде, где \
первичны семантика переноса.",
            },
        ),
    ),
    (
        "jnb",
        entry_t(
            Category::ControlFlow,
            "Jump if Not Below (unsigned) — synonym of `jae` (CF=0).",
            "Переход если НЕ меньше (беззнаковое) — синоним `jae` (CF=0).",
            super::HintTiers {
                compact_en: "Jump if CF=0 (unsigned >=, no borrow); alias for jae.",
                compact_ru: "Переход если CF=0 (беззнаковое >=, нет заёма); псевдоним jae.",
                educational_en: "\
`jnb` (Jump if Not Below, unsigned) is a bytecode synonym of `jae` and `jnc`, all branching \
when CF=0. In C `if ((unsigned)a >= (unsigned)b)`. \
Signed/unsigned pairing: `jnb`/`jae` (CF=0, unsigned) vs `jnl`/`jge` (SF=OF, signed). \
The mnemonic emphasises absence of 'below'; `jae` emphasises 'above or equal'. \
A common mistake: using `jnl` (signed >=) where `jnb` (unsigned >=) is needed.",
                educational_ru: "\
`jnb` (Jump if Not Below, беззнаковое) — синоним `jae` и `jnc`; все выполняют \
переход при CF=0. В C: `if ((unsigned)a >= (unsigned)b)`. \
Пара: `jnb`/`jae` (CF=0, беззнаковое) против `jnl`/`jge` (SF=OF, знаковое). \
Мнемоника подчёркивает отсутствие «ниже». \
Типичная ошибка: `jnl` (знаковое >=) вместо `jnb` (беззнаковое >=).",
            },
        ),
    ),
    (
        "js",
        entry_t(
            Category::ControlFlow,
            "Jump if Sign — taken when SF=1 (result was negative).",
            "Переход если знак — при SF=1 (результат был отрицательным).",
            super::HintTiers {
                compact_en: "Jump if SF=1 (MSB set; negative in signed view).",
                compact_ru: "Переход если SF=1 (старший бит установлен; отрицательное).",
                educational_en: "\
`js` (Jump if Sign) branches when SF=1 — the most significant bit of the result was 1, \
which in two's-complement means the value is negative as a signed integer. \
It does NOT check for signed overflow; a large unsigned value with MSB=1 also triggers `js`. \
Common use: `dec eax; js underflow` detects when a counter went below zero without a \
separate compare. In C `if (x < 0)` on a signed variable compiles to `test`/`cmp` + `js`. \
Contrast with `jo` (overflow flag) which detects signed arithmetic overflow specifically.",
                educational_ru: "\
`js` (Jump if Sign) выполняет переход при SF=1 — старший бит результата равен 1, что в \
дополнительном коде означает отрицательное значение как знаковое целое. \
Флаг знакового переполнения НЕ проверяется; большое беззнаковое значение с MSB=1 тоже \
активирует `js`. \
Частое применение: `dec eax; js underflow` обнаруживает уход счётчика ниже нуля. \
В C `if (x < 0)` для знаковой переменной компилируется в `test`/`cmp` + `js`. \
Сравните с `jo` (флаг переполнения) — только знаковое арифметическое переполнение.",
            },
        ),
    ),
    (
        "jns",
        entry_t(
            Category::ControlFlow,
            "Jump if No Sign — taken when SF=0 (result was non-negative).",
            "Переход если нет знака — при SF=0 (результат неотрицательный).",
            super::HintTiers {
                compact_en: "Jump if SF=0 (MSB clear; non-negative).",
                compact_ru: "Переход если SF=0 (старший бит сброшен; неотрицательное).",
                educational_en: "\
`jns` (Jump if No Sign) branches when SF=0 — the MSB was 0, meaning non-negative in \
two's-complement. Like `js`, it does not imply no overflow; OF may still be 1. \
Typical use: `dec eax; jns non_negative` loops while counter stays >= 0. \
In C `if (x >= 0)` on a signed type compiles to `test`/`cmp` + `jns`. \
Also seen after `sar` (arithmetic shift right) to test the pre-shift sign.",
                educational_ru: "\
`jns` (Jump if No Sign) выполняет переход при SF=0 — старший бит равен 0, \
то есть значение неотрицательно в дополнительном коде. Как и `js`, не гарантирует \
отсутствия переполнения. \
Типичное применение: `dec eax; jns non_negative` — цикл пока счётчик >= 0. \
В C `if (x >= 0)` для знакового типа компилируется в `test`/`cmp` + `jns`. \
Встречается и после `sar` для проверки знака до сдвига.",
            },
        ),
    ),
    (
        "jo",
        entry_t(
            Category::ControlFlow,
            "Jump if Overflow — taken when OF=1 (signed overflow happened).",
            "Переход при переполнении — OF=1 (произошло знаковое переполнение).",
            super::HintTiers {
                compact_en: "Jump if OF=1 (signed arithmetic overflow occurred).",
                compact_ru: "Переход если OF=1 (знаковое арифметическое переполнение).",
                educational_en: "\
`jo` (Jump if Overflow) branches when OF=1, set when signed arithmetic produces a result \
that wraps outside the signed representable range (pos+pos=neg, or neg+neg=pos). \
Classic safe-add pattern: `add eax, ebx; jo overflow`. \
OF and CF are orthogonal: unsigned overflow sets CF; signed overflow sets OF; both can \
occur simultaneously (e.g. LONG_MIN + LONG_MIN). \
In Rust debug builds, overflow checks test OF via `jo`; release builds use wrapping semantics.",
                educational_ru: "\
`jo` (Jump if Overflow) выполняет переход при OF=1 — знаковая арифметика вышла за \
границы диапазона (положит.+положит.=отрицат. или наоборот). \
Паттерн безопасного сложения: `add eax, ebx; jo overflow`. \
OF и CF ортогональны: беззнаковое переполнение — CF; знаковое — OF; оба могут быть \
одновременно (напр., LONG_MIN + LONG_MIN). \
Rust debug-сборки проверяют OF через `jo`; release — семантика wrapping.",
            },
        ),
    ),
    (
        "jno",
        entry_t(
            Category::ControlFlow,
            "Jump if No Overflow — taken when OF=0.",
            "Переход если нет переполнения — OF=0.",
            super::HintTiers {
                compact_en: "Jump if OF=0 (no signed overflow in last arithmetic).",
                compact_ru: "Переход если OF=0 (нет знакового переполнения).",
                educational_en: "\
`jno` (Jump if No Overflow) branches when OF=0 — signed arithmetic completed without \
overflow. It is the complement of `jo`: `add eax, ebx; jno ok; <overflow_handler>`. \
OF=0 does not imply no carry (CF may still be 1); unsigned and signed overflow are \
orthogonal on x86. Rust debug builds use `jno` to reach the non-trapping path.",
                educational_ru: "\
`jno` (Jump if No Overflow) выполняет переход при OF=0 — знаковая арифметика завершилась \
без переполнения. Дополнение к `jo`: `add eax, ebx; jno ok; <обработчик>`. \
OF=0 не означает отсутствия CF; беззнаковое и знаковое переполнения ортогональны на x86. \
Rust debug-сборки используют `jno` для нормального пути.",
            },
        ),
    ),
    (
        "jp",
        entry_t(
            Category::ControlFlow,
            "Jump if Parity (even) — taken when PF=1 (low byte has an even number of set bits).",
            "Переход если чётность — PF=1 (в младшем байте чётное число единиц).",
            super::HintTiers {
                compact_en: "Jump if PF=1 (even parity in low byte); NaN detection in FP code.",
                compact_ru: "Переход если PF=1 (чётная чётность в младшем байте); NaN во FP-коде.",
                educational_en: "\
`jp` (Jump if Parity) branches when PF=1 — the low 8 bits of the result contain an even \
number of set bits. Originally for serial parity checking; in modern code it signals an \
unordered (NaN) result from x87/SSE FP comparisons (`FCOM`, `UCOMISD` set PF=1 for NaN). \
Compilers emit `jp`/`jnp` after FP compares to handle NaN branches (`isnan` checks, \
IEEE 754 unordered paths). In integer code PF is almost never tested directly.",
                educational_ru: "\
`jp` (Jump if Parity) выполняет переход при PF=1 — младшие 8 бит результата содержат \
чётное число единичных битов. Изначально для проверки чётности в последовательной связи; \
в современном коде сигнализирует об упорядоченности NaN в FP-сравнениях \
(`FCOM`, `UCOMISD` устанавливают PF=1 для NaN). \
Компиляторы генерируют `jp`/`jnp` после FP-сравнений для обработки NaN-ветвей. \
В целочисленном коде PF почти не проверяется напрямую.",
            },
        ),
    ),
    (
        "jpe",
        entry_t(
            Category::ControlFlow,
            "Jump if Parity Even — synonym of `jp`.",
            "Переход при чётности — синоним `jp`.",
            super::HintTiers {
                compact_en: "Jump if PF=1 (even parity); alias for jp.",
                compact_ru: "Переход если PF=1 (чётная чётность); псевдоним jp.",
                educational_en: "\
`jpe` (Jump if Parity Even) is the bytecode synonym of `jp`; both branch when PF=1. \
The mnemonic names the 'even' variant explicitly, contrasting with `jpo` (odd). \
Primary modern use: detect NaN/unordered results from x87 or SSE FP compares.",
                educational_ru: "\
`jpe` (Jump if Parity Even) — синоним `jp`; оба выполняют переход при PF=1. \
Мнемоника явно называет «чётный» вариант в отличие от `jpo` (нечётная чётность). \
Основное современное применение: обнаружение NaN/неупорядоченных результатов FP.",
            },
        ),
    ),
    (
        "jnp",
        entry_t(
            Category::ControlFlow,
            "Jump if No Parity — taken when PF=0 (odd number of set bits).",
            "Переход если нечётность — PF=0 (нечётное число единиц).",
            super::HintTiers {
                compact_en: "Jump if PF=0 (odd parity; ordered FP compare result).",
                compact_ru: "Переход если PF=0 (нечётная чётность; упорядоченный FP).",
                educational_en: "\
`jnp` (Jump if No Parity) branches when PF=0 — odd bit count, meaning the FP comparison \
result was ordered (no NaN). Synonym: `jpo`. \
In SSE/x87: `ucomisd xmm0, xmm1; jnp ordered_path` ensures neither operand was NaN. \
In integer code PF=0 is almost never tested; `jnp` in integer-only code is unusual.",
                educational_ru: "\
`jnp` (Jump if No Parity) выполняет переход при PF=0 — нечётное число единиц, то есть \
результат FP-сравнения упорядочен (NaN не участвовал). Синоним: `jpo`. \
В SSE/x87: `ucomisd xmm0, xmm1; jnp ordered_path` — гарантия отсутствия NaN. \
В целочисленном коде PF=0 почти не проверяется.",
            },
        ),
    ),
    (
        "jpo",
        entry_t(
            Category::ControlFlow,
            "Jump if Parity Odd — synonym of `jnp`.",
            "Переход при нечётности — синоним `jnp`.",
            super::HintTiers {
                compact_en: "Jump if PF=0 (odd parity); alias for jnp.",
                compact_ru: "Переход если PF=0 (нечётная чётность); псевдоним jnp.",
                educational_en: "\
`jpo` (Jump if Parity Odd) is the bytecode synonym of `jnp`; both branch when PF=0. \
The mnemonic names the 'odd' variant for clarity opposite `jpe`. \
Primary use: FP ordered-result detection after x87/SSE compares.",
                educational_ru: "\
`jpo` (Jump if Parity Odd) — синоним `jnp`; оба выполняют переход при PF=0. \
Мнемоника называет «нечётный» вариант в противовес `jpe`. \
Основное применение: обнаружение упорядоченного FP-результата.",
            },
        ),
    ),
    (
        "jcxz",
        entry_t(
            Category::ControlFlow,
            "Jump if CX=0 (16-bit operand size). Tests CX directly, not flags.",
            "Переход если CX=0 (16-битный режим). Проверяет регистр напрямую, не флаги.",
            super::HintTiers {
                compact_en: "Jump if CX=0; tests register directly, flags untouched.",
                compact_ru: "Переход если CX=0; проверяет регистр напрямую, флаги не трогает.",
                educational_en: "\
`jcxz label` branches if CX is zero without reading or modifying any flags. \
Predates flag-based Jcc as a loop guard preventing `loop` executing 65536 times when CX=0. \
Unlike `cmp cx, 0; je label`, `jcxz` leaves EFLAGS untouched. \
Only encodable with a short 8-bit signed relative offset; cannot reach far targets. \
In modern x86-64 `jecxz`/`jrcxz` are preferred; the 16-bit CX form is almost never used.",
                educational_ru: "\
`jcxz label` выполняет переход, если CX равен нулю, не затрагивая флаги. \
Предшествует Jcc как охранник `loop`, предотвращающий 65536 итераций при CX=0. \
В отличие от `cmp cx, 0; je label`, `jcxz` не меняет EFLAGS. \
Кодируется только с коротким 8-битным смещением; дальние цели недостижимы. \
В современном x86-64 предпочтительны `jecxz`/`jrcxz`.",
            },
        ),
    ),
    (
        "jecxz",
        entry_t(
            Category::ControlFlow,
            "Jump if ECX=0 (32-bit operand size). Tests ECX directly, not flags.",
            "Переход если ECX=0 (32-битный режим). Проверяет регистр напрямую, не флаги.",
            super::HintTiers {
                compact_en: "Jump if ECX=0; tests register directly, flags unchanged.",
                compact_ru: "Переход если ECX=0; проверяет регистр напрямую, флаги не меняются.",
                educational_en: "\
`jecxz label` branches if ECX is zero without touching flags. \
32-bit counterpart of `jcxz`; predecessor of `jrcxz` in x64. \
Typical guard before `loop`/`rep`: `loop` with ECX=0 would iterate 2^32 times. \
Only supports short (8-bit) relative offset. \
In 64-bit code, prefer `jrcxz` or `test ecx, ecx; jz label` (encodable with 32-bit offset).",
                educational_ru: "\
`jecxz label` выполняет переход, если ECX равен нулю, не затрагивая флаги. \
32-битный аналог `jcxz`; предшественник `jrcxz` в x64. \
Охрана перед `loop`/`rep`: `loop` при ECX=0 выполнит 2^32 итераций. \
Только короткое (8-битное) смещение. \
В 64-битном коде предпочтительны `jrcxz` или `test ecx, ecx; jz label`.",
            },
        ),
    ),
    (
        "jrcxz",
        entry_t(
            Category::ControlFlow,
            "Jump if RCX=0 (64-bit operand size). Tests RCX directly, not flags. **x64-only**.",
            "Переход если RCX=0 (64-битный режим). Проверяет регистр напрямую, не флаги. **Только x64**.",
            super::HintTiers {
                compact_en: "Jump if RCX=0 (x64 only); tests register, flags untouched.",
                compact_ru: "Переход если RCX=0 (только x64); проверяет регистр, флаги не трогает.",
                educational_en: "\
`jrcxz label` branches if RCX is zero without modifying any flags. x64-only. \
64-bit successor of `jecxz` for pre-loop guard when counter is in RCX. \
Only supports 8-bit signed relative offset; cannot reach far targets. \
Compilers generally prefer `test rcx, rcx; jz label` which is encodable with a 32-bit \
offset and behaves identically.",
                educational_ru: "\
`jrcxz label` выполняет переход, если RCX равен нулю, не изменяя флаги. Только x64. \
64-битный преемник `jecxz` как охранник перед циклом при счётчике в RCX. \
Только 8-битное знаковое смещение; дальние цели недостижимы. \
Компиляторы обычно предпочитают `test rcx, rcx; jz label` с 32-битным смещением.",
            },
        ),
    ),
    // ── String operations ────────────────────────────────────────────────
    (
        "movs",
        entry_t(
            Category::String,
            "MOVe String. **x32**: copy [ESI] → [EDI], advance both. **x64**: [RSI] → [RDI]. Element size from suffix (b/w/d/q). DF controls direction. Pair with `rep` for memcpy.",
            "Копирование строки. **x32**: [ESI] → [EDI], оба сдвигаются. **x64**: [RSI] → [RDI]. Размер элемента из суффикса (b/w/d/q). Направление от DF. С `rep` = memcpy.",
            super::HintTiers {
                compact_en: "Move string (DS:RSI → ES:RDI, advance per DF).",
                compact_ru: "Копировать строку (DS:RSI → ES:RDI, сдвиг по DF).",
                educational_en: "\
`movs` copies one element from implicit source DS:RSI (x32: DS:ESI) to implicit destination \
ES:RDI (x32: ES:EDI), then advances both pointers by the element size. \
Suffix selects size: `movsb` (1 byte), `movsw` (2), `movsd` (4), `movsq` (8, x64 only). \
The Direction Flag (`DF`) controls the advance direction: `DF=0` (cleared by `cld`) \
increments both pointers; `DF=1` (set by `std`) decrements them for reverse copies. \
Paired with `rep` (RCX iterations), `rep movsb` is the modern fast-path for medium \
`memcpy` on Intel CPUs with ERMS / FSRM microcode acceleration.",
                educational_ru: "\
`movs` копирует один элемент из неявного источника DS:RSI (x32: DS:ESI) в неявный \
приёмник ES:RDI (x32: ES:EDI) и сдвигает оба указателя на размер элемента. \
Суффикс задаёт размер: `movsb` (1 байт), `movsw` (2), `movsd` (4), `movsq` (8, x64). \
Флаг `DF` определяет направление: `DF=0` (сброшен `cld`) — оба растут; \
`DF=1` (установлен `std`) — уменьшаются, что даёт реверсное копирование. \
В паре с `rep` (`RCX` итераций) `rep movsb` — быстрый путь компилятора для `memcpy` \
среднего размера на Intel с поддержкой ERMS / FSRM.",
            },
        ),
    ),
    (
        "stos",
        entry_t(
            Category::String,
            "STOre String. **x32**: write AL/AX/EAX into [EDI], advance EDI. **x64**: same with RAX/[RDI]. Pair with `rep` for memset.",
            "Запись строки. **x32**: AL/AX/EAX в [EDI], сдвинуть EDI. **x64**: то же с RAX/[RDI]. С `rep` = memset.",
            super::HintTiers {
                compact_en: "Store AL/AX/EAX/RAX → ES:RDI, advance RDI per DF.",
                compact_ru: "Записать AL/AX/EAX/RAX → ES:RDI, сдвинуть RDI по DF.",
                educational_en: "\
`stos` writes the accumulator (AL / AX / EAX / RAX, chosen by suffix) to the memory \
location at ES:RDI (x32: ES:EDI), then advances RDI by the element size per `DF`. \
The data source is solely the accumulator — no second memory operand exists. \
Paired with `rep` and RCX holding the byte count, `rep stosb` is the canonical `memset` \
lowering: load the fill byte into AL, the count into RCX, emit one `rep stosb`. \
On Intel ERMS / FSRM-capable CPUs this outperforms scalar loops for buffers in the \
kilobyte range.",
                educational_ru: "\
`stos` записывает аккумулятор (AL / AX / EAX / RAX — по суффиксу) по адресу ES:RDI \
(x32: ES:EDI) и сдвигает RDI на размер элемента по `DF`. \
Источник данных — только аккумулятор, второго операнда в памяти нет. \
В паре с `rep` и счётчиком в RCX `rep stosb` — канонический `memset`: \
кладём байт-заполнитель в AL, длину в RCX, испускаем один `rep stosb`. \
На Intel с ERMS / FSRM это быстрее скалярного цикла для буферов от нескольких килобайт.",
            },
        ),
    ),
    (
        "lods",
        entry_t(
            Category::String,
            "LOaD String — read [ESI/RSI] into AL/AX/EAX/RAX, advance the index register.",
            "Чтение строки — [ESI/RSI] в AL/AX/EAX/RAX, сдвинуть индексный регистр.",
            super::HintTiers {
                compact_en: "Load DS:RSI → AL/AX/EAX/RAX, advance RSI per DF.",
                compact_ru: "Загрузить DS:RSI → AL/AX/EAX/RAX, сдвинуть RSI по DF.",
                educational_en: "\
`lods` reads one element from DS:RSI (x32: DS:ESI) into the accumulator AL / AX / EAX / \
RAX (suffix-selected: `lodsb`, `lodsw`, `lodsd`, `lodsq`), then advances RSI per `DF`. \
Unlike `movs` and `stos`, `lods` is rarely used with `rep` because each iteration \
overwrites the accumulator, leaving only the last value. \
It appears in hand-written loops that load and transform each element in sequence, \
often paired with a subsequent computation and `stos` write.",
                educational_ru: "\
`lods` читает один элемент из DS:RSI (x32: DS:ESI) в аккумулятор AL / AX / EAX / RAX \
(по суффиксу: `lodsb`, `lodsw`, `lodsd`, `lodsq`) и сдвигает RSI по `DF`. \
В отличие от `movs` и `stos`, с `rep` почти не используется: каждая итерация \
перезаписывает аккумулятор, оставляя лишь последнее значение. \
Встречается в рукописных циклах, загружающих и преобразующих элементы поочерёдно, \
нередко в паре с вычислением и записью через `stos`.",
            },
        ),
    ),
    (
        "scas",
        entry_t(
            Category::String,
            "SCAn String — compare AL/AX/EAX/RAX against [EDI/RDI] (sets flags), advance EDI/RDI. Pair with `repne` for `strchr`.",
            "Поиск в строке — сравнить AL/AX/EAX/RAX с [EDI/RDI] (выставить флаги), сдвинуть EDI/RDI. С `repne` = `strchr`.",
            super::HintTiers {
                compact_en: "Scan: compare accumulator vs ES:RDI, set flags, advance RDI.",
                compact_ru: "Сканирование: аккумулятор vs ES:RDI, флаги, сдвинуть RDI.",
                educational_en: "\
`scas` subtracts the memory byte/word/dword/qword at ES:RDI from the accumulator and sets \
flags exactly as `cmp` would, without storing the result, then advances RDI per `DF`. \
The accumulator is the search key; RDI scans the target buffer. \
Paired with `repne`/`repnz` (repeat while ZF=0), `repne scasb` implements `strchr` and \
`memchr`: scan until AL matches the byte at RDI (ZF=1) or RCX reaches zero. \
After the loop, RDI is one past the found element; subtract the element size for the \
exact address.",
                educational_ru: "\
`scas` вычитает байт/слово из ES:RDI из аккумулятора и выставляет флаги как `cmp`, \
не сохраняя результат, затем сдвигает RDI по `DF`. \
Аккумулятор — искомый ключ; RDI обходит целевой буфер. \
В паре с `repne`/`repnz` (повтор пока ZF=0) `repne scasb` реализует `strchr` и \
`memchr`: сканирование до совпадения AL с байтом по RDI (ZF=1) или исчерпания RCX. \
После цикла RDI стоит на один элемент дальше найденного.",
            },
        ),
    ),
    (
        "cmps",
        entry_t(
            Category::String,
            "CoMPare Strings — compare [ESI/RSI] vs [EDI/RDI], advance both. Pair with `repe` for `memcmp`.",
            "Сравнение строк — [ESI/RSI] vs [EDI/RDI], оба сдвигаются. С `repe` = `memcmp`.",
            super::HintTiers {
                compact_en: "Compare DS:RSI vs ES:RDI, set flags, advance both per DF.",
                compact_ru: "Сравнить DS:RSI с ES:RDI, флаги, сдвинуть оба по DF.",
                educational_en: "\
`cmps` subtracts ES:RDI from DS:RSI, sets flags identically to `cmp`, discards the \
difference, then advances both RSI and RDI per `DF`. \
Paired with `repe`/`repz` (repeat while ZF=1, i.e. bytes are equal), `repe cmpsb` \
implements `memcmp`: advance through two buffers in lock-step until a difference is found \
or RCX reaches zero. \
After the loop: ZF=1 means all bytes matched; ZF=0 means a difference was found, with \
CF/SF providing the sign for a three-way comparison result.",
                educational_ru: "\
`cmps` вычитает ES:RDI из DS:RSI, выставляет флаги как `cmp`, отбрасывает результат \
и сдвигает оба указателя по `DF`. \
В паре с `repe`/`repz` (повтор пока ZF=1, байты равны) `repe cmpsb` реализует \
`memcmp`: синхронный обход двух буферов до первого несовпадения или RCX=0. \
После цикла: ZF=1 — все байты совпали; ZF=0 — найдено различие, CF/SF дают знак \
для трёхзначного результата сравнения.",
            },
        ),
    ),
    (
        "rep",
        entry_t(
            Category::String,
            "Repeat prefix — execute the string instruction ECX (x32) / RCX (x64) times, decrementing the counter each iteration.",
            "Префикс повторения — выполнить строковую инструкцию ECX (x32) / RCX (x64) раз, уменьшая счётчик на каждой итерации.",
            super::HintTiers {
                compact_en: "REP prefix — repeat string op RCX times (unconditional).",
                compact_ru: "Префикс REP — повторить строковую op RCX раз (безусловно).",
                educational_en: "\
`rep` is a prefix byte (`0xF3`) that turns a string instruction into a counted loop: the \
CPU decrements ECX (x32) or RCX (x64) after each iteration and stops when the counter \
reaches zero. No ZF condition applies — this is the unconditional form. \
For `movs` and `stos` the exit condition is purely the counter, making `rep movsb` the \
canonical `memcpy` and `rep stosb` the canonical `memset` lowering. \
On Intel CPUs with ERMS (Enhanced REP MOVSB/STOSB) or FSRM (Fast Short REP MOV), the \
microcode handles cache-line bursts internally, often outperforming hand-unrolled loops \
for buffers in the kilobyte range.",
                educational_ru: "\
`rep` — байт-префикс (`0xF3`), превращающий строковую инструкцию в счётный цикл: CPU \
уменьшает ECX (x32) или RCX (x64) после каждой итерации и останавливается при нулевом \
счётчике. Условия по ZF нет — это безусловная форма. \
Для `movs` и `stos`: `rep movsb` — канонический `memcpy`, `rep stosb` — `memset`. \
На Intel с ERMS / FSRM микрокод обрабатывает кэш-линии пакетами, часто обгоняя \
развёрнутые вручную циклы для буферов в диапазоне килобайт.",
            },
        ),
    ),
    (
        "repe",
        entry_t(
            Category::String,
            "Repeat-while-Equal — like `rep` but also exits when ZF=0. Pairs with `cmps` / `scas`.",
            "Повторение пока равно — как `rep`, но выход и при ZF=0. С `cmps` / `scas`.",
            super::HintTiers {
                compact_en: "REPE — repeat while RCX>0 AND ZF=1 (equal); used with cmps/scas.",
                compact_ru: "REPE — повтор пока RCX>0 И ZF=1 (равно); с cmps/scas.",
                educational_en: "\
`repe` (synonym `repz`, prefix `0xF3`) adds a ZF condition: the loop continues only while \
RCX > 0 AND ZF = 1 (last comparison set \"equal\"). \
The primary use is `repe cmpsb` — compare two byte buffers element by element, stopping \
at the first differing byte or when RCX hits zero — the classic `memcmp` lowering. \
After the loop: ZF=1 means all bytes matched; ZF=0 means RSI-1 and RDI-1 point to the \
first differing pair. `repe scasb` scans while bytes equal the accumulator.",
                educational_ru: "\
`repe` (синоним `repz`, префикс `0xF3`) добавляет условие ZF: цикл продолжается только \
пока RCX > 0 И ZF = 1 (последнее сравнение дало «равно»). \
Основное применение — `repe cmpsb`: синхронный обход двух буферов до первого \
несовпадения или RCX=0 — классическая реализация `memcmp`. \
ZF=1 — все байты совпали; ZF=0 — RSI-1 и RDI-1 указывают на первую несовпадающую пару. \
`repe scasb` сканирует, пока байты равны аккумулятору.",
            },
        ),
    ),
    (
        "repz",
        entry_t(
            Category::String,
            "Repeat-while-Zero — synonym of `repe`.",
            "Повторение пока ZF=1 — синоним `repe`.",
            super::HintTiers {
                compact_en: "REPZ — synonym of REPE (0xF3); repeat while RCX>0 AND ZF=1.",
                compact_ru: "REPZ — синоним REPE (0xF3); повтор пока RCX>0 И ZF=1.",
                educational_en: "\
`repz` is the assembler alias for `repe` — both assemble to prefix byte `0xF3`. \
The name emphasises the ZF=1 (\"zero-difference\" subtraction) exit condition. \
Disassemblers choose between `repz` and `repe` based on convention or context; both \
mean identical behaviour. See `repe` for the full description.",
                educational_ru: "\
`repz` — синоним `repe`; оба кодируются байтом `0xF3`. \
Название акцентирует условие ZF=1 («нулевая» разность вычитания). \
Дизассемблеры выбирают между `repz` и `repe` по соглашению; поведение идентично. \
Полное описание — в статье `repe`.",
            },
        ),
    ),
    (
        "repne",
        entry_t(
            Category::String,
            "Repeat-while-Not-Equal — like `rep` but also exits when ZF=1. Pairs with `scas` for `strlen`.",
            "Повторение пока не равно — как `rep`, но выход и при ZF=1. С `scas` = `strlen`.",
            super::HintTiers {
                compact_en: "REPNE — repeat while RCX>0 AND ZF=0 (not equal); strlen/memchr.",
                compact_ru: "REPNE — повтор пока RCX>0 И ZF=0 (не равно); strlen/memchr.",
                educational_en: "\
`repne` (synonym `repnz`, prefix `0xF2`) continues while RCX > 0 AND ZF = 0 (last \
comparison was not equal). \
`repne scasb` with AL=0 is the classic `strlen` idiom: set RCX to a large sentinel, scan \
until a NUL byte is found; length = sentinel - RCX - 1. \
`repne scasb` with AL=target_byte implements `memchr`. \
After the loop: ZF=1 — match found (RDI-1 is the address); ZF=0 — buffer exhausted.",
                educational_ru: "\
`repne` (синоним `repnz`, префикс `0xF2`) продолжает пока RCX > 0 И ZF = 0 (не равно). \
`repne scasb` с AL=0 — классическая реализация `strlen`: задаём большой RCX, сканируем \
до NUL-байта; длина = sentinel − RCX − 1. \
`repne scasb` с AL=нужный_байт реализует `memchr`. \
После цикла: ZF=1 — совпадение найдено (RDI-1 — адрес); ZF=0 — буфер исчерпан.",
            },
        ),
    ),
    (
        "repnz",
        entry_t(
            Category::String,
            "Repeat-while-Not-Zero — synonym of `repne`.",
            "Повторение пока ZF=0 — синоним `repne`.",
            super::HintTiers {
                compact_en: "REPNZ — synonym of REPNE (0xF2); repeat while RCX>0 AND ZF=0.",
                compact_ru: "REPNZ — синоним REPNE (0xF2); повтор пока RCX>0 И ZF=0.",
                educational_en: "\
`repnz` is the assembler alias for `repne` — both assemble to prefix byte `0xF2`. \
The name emphasises the ZF=0 (\"non-zero\" subtraction result) exit condition. \
Both names appear in disassembler output for `repnz cmpsb`, `repnz scasb`, etc. \
See `repne` for the full description including the `strlen` and `memchr` idioms.",
                educational_ru: "\
`repnz` — синоним `repne`; оба кодируются байтом `0xF2`. \
Название акцентирует условие ZF=0 («ненулевой» результат вычитания). \
Оба имени встречаются в выводе дизассемблера. \
Полное описание с `strlen` и `memchr` — в статье `repne`.",
            },
        ),
    ),
    // ── System / synchronisation ─────────────────────────────────────────
    (
        "syscall",
        entry_t(
            Category::System,
            "Fast system call (x64-only) — switches to ring 0, RIP→RCX, RFLAGS→R11, jumps to LSTAR MSR. Linux x64 system-call path.",
            "Быстрый системный вызов (только x64) — переход в ring 0, RIP→RCX, RFLAGS→R11, прыжок по LSTAR MSR. Путь системных вызовов в Linux x64.",
            super::HintTiers {
                compact_en: "Fast syscall (x64): RIP→RCX, RFLAGS→R11, jump to LSTAR.",
                compact_ru: "Быстрый syscall (x64): RIP→RCX, RFLAGS→R11, прыжок по LSTAR.",
                educational_en: "\
`syscall` is the x64-only fast system-call instruction, replacing the legacy `int 0x80` path. \
On entry the CPU saves RIP into RCX and RFLAGS into R11, masks RFLAGS per SFMASK MSR, \
then jumps to the address in LSTAR MSR (the kernel's syscall handler). \
Under the System V ABI: syscall number in RAX; arguments in RDI, RSI, RDX, R10, R8, R9 \
(note R10 instead of RCX, which is clobbered by the hardware save). \
On Windows x64, the same instruction is used with a different ABI and LSTAR target \
(KiSystemCall64 in ntoskrnl). `sysret` reverses: RCX→RIP, R11→RFLAGS, drops to ring 3.",
                educational_ru: "\
`syscall` — только-x64 быстрый системный вызов, замена устаревшего `int 0x80`. \
При входе CPU сохраняет RIP в `RCX` и RFLAGS в `R11`, маскирует RFLAGS по MSR SFMASK \
и прыгает по адресу из MSR LSTAR (обработчик ядра). \
По ABI System V: номер вызова в RAX, аргументы в RDI, RSI, RDX, `R10`, R8, R9 \
(`R10` вместо RCX — тот затирается аппаратно). \
В Windows x64 та же инструкция, другой ABI и цель LSTAR (KiSystemCall64 в ntoskrnl). \
`sysret` выполняет обратное: RCX→RIP, R11→RFLAGS, понижает до ring 3.",
            },
        ),
    ),
    (
        "sysret",
        entry_t(
            Category::System,
            "Return from `syscall` — RCX→RIP, R11→RFLAGS, drops back to ring 3. **x64-only**.",
            "Возврат из `syscall` — RCX→RIP, R11→RFLAGS, обратно в ring 3. **Только x64**.",
            super::HintTiers {
                compact_en: "Syscall return (x64): RCX→RIP, R11→RFLAGS, ring 0→3.",
                compact_ru: "Возврат из syscall (x64): RCX→RIP, R11→RFLAGS, ring 0→3.",
                educational_en: "\
`sysret` is the kernel-side complement to `syscall`: it copies RCX back into RIP and R11 \
back into RFLAGS, restoring the user-space instruction pointer and flags, then drops \
privilege back to ring 3. Valid in ring 0 only; executing in user mode raises #GP. \
Under Linux, RAX holds the syscall return value before `sysret` executes. \
A speculative-execution path through `sysret` was at the heart of Spectre-v1/v2 \
mitigations (IBRS, retpoline) because the CPU mispredicts the restored RIP target.",
                educational_ru: "\
`sysret` — ядерная пара к `syscall`: копирует `RCX` обратно в RIP, `R11` — в RFLAGS, \
восстанавливая указатель инструкции и флаги user-space, и снижает привилегию до ring 3. \
Допустима только в ring 0; в user mode вызывает #GP. \
В Linux RAX содержит возвращаемое значение вызова до выполнения `sysret`. \
Спекулятивный путь через `sysret` лежал в основе уязвимостей Spectre-v1/v2 \
(IBRS, retpoline): CPU неверно предсказывает восстановленный адрес RIP.",
            },
        ),
    ),
    (
        "int",
        entry_gt(
            Category::System,
            "Software interrupt — calls the IDT vector. `int 3` is the debugger breakpoint (single-byte 0xCC).",
            "Программное прерывание — вызов вектора IDT. `int 3` = брейкпоинт отладчика (один байт 0xCC).",
            "Anti-debug: `int 3` raises a breakpoint exception even without a software bp set; `int 2D` (Windows kernel debugger probe) goes one further — when no debugger is attached, the next byte is consumed; when one is, it isn't. Both probe \"is a debugger watching\".",
            "Анти-debug: `int 3` вызывает breakpoint-исключение даже без программной точки; `int 2D` (Windows-kernel debugger probe) идёт дальше — без отладчика следующий байт пропускается, с отладчиком — нет. Оба способа проверяют \"следит ли отладчик\".",
            super::HintTiers {
                compact_en: "Software interrupt n — call IDT[n]; `int 3` (0xCC) = debugger BP.",
                compact_ru: "Программное прерывание n — вызов IDT[n]; `int 3` (0xCC) = BP отладчика.",
                educational_en: "\
`int n` triggers a software interrupt by looking up vector `n` in the IDT (Interrupt \
Descriptor Table) and calling the corresponding handler. \
`int 3` (opcode `0xCC`, 1 byte) is architecturally the breakpoint exception (#BP): \
debuggers patch code with `0xCC` to install software breakpoints. \
`int 0x80` is the legacy Linux x32 syscall path (EAX = syscall number, arguments in \
EBX/ECX/EDX/ESI/EDI/EBP). \
`int 0x2E` is the Windows legacy syscall gate. \
`int 0x2D` is a Windows kernel debugger probe (see gotcha).",
                educational_ru: "\
`int n` вызывает программное прерывание, находя вектор `n` в IDT и передавая управление \
соответствующему обработчику. \
`int 3` (опкод `0xCC`, 1 байт) — архитектурное исключение точки останова (#BP): \
отладчики патчат код байтом `0xCC` для программных breakpoint'ов. \
`int 0x80` — устаревший путь syscall в Linux x32 (EAX = номер вызова, аргументы в \
EBX/ECX/EDX/ESI/EDI/EBP). \
`int 0x2E` — устаревший шлюз syscall Windows. \
`int 0x2D` — зонд ядерного отладчика Windows (см. gotcha).",
            },
            super::HintTiers {
                compact_en: "`int 3` = instant BP; `int 2D` = Win kernel debug probe (byte-skip trick).",
                compact_ru: "`int 3` — мгновенный BP; `int 2D` — зонд Win kernel debugger (байт-пропуск).",
                educational_en: "\
`int 3` (`0xCC`) raises #BP regardless of whether a software breakpoint is set — executing \
it directly signals the debugger. \
`int 2D` (`0xCD 0x2D`) is a Windows kernel debugger probe: if no kernel debugger is \
attached the instruction behaves normally and EIP advances past the next byte (consuming \
it); if KD is attached, EIP is not advanced, so the byte after `int 2D` is re-executed. \
This creates a divergence: code executed differently under a kernel debugger vs. without, \
used to detect analysis environments.",
                educational_ru: "\
`int 3` (`0xCC`) вызывает #BP независимо от наличия программной точки останова — \
прямое его исполнение немедленно сигнализирует отладчику. \
`int 2D` (`0xCD 0x2D`) — зонд ядерного отладчика Windows: без KD инструкция выполняется \
нормально и EIP продвигается через следующий байт (пропуская его); при подключённом KD \
EIP не продвигается, и следующий байт исполняется повторно. \
Это создаёт дивергенцию поведения: код работает по-разному с ядерным отладчиком и без, \
что используется для обнаружения аналитических сред.",
            },
        ),
    ),
    (
        "into",
        entry_t(
            Category::System,
            "Trap on overflow — fires `int 4` if OF=1. **x32-only** — invalid opcode in x64 mode.",
            "Прерывание при переполнении — `int 4` если OF=1. **Только x32** — в x64 это недействительный опкод.",
            super::HintTiers {
                compact_en: "Overflow trap: call int 4 if OF=1; x32-only (#UD in x64).",
                compact_ru: "Ловушка переполнения: int 4 если OF=1; только x32 (#UD в x64).",
                educational_en: "\
`into` checks the Overflow Flag (OF) and, if set, raises software interrupt 4 (the \
overflow handler). If OF=0 it is a no-op. In x32 mode the opcode is `0xCE`. \
In x64 (64-bit long mode) `0xCE` is an invalid opcode and raises #UD, making `into` \
architecturally unavailable in modern user-mode binaries. \
Pascal and older Borland C++ used `into` after signed arithmetic for checked-arithmetic \
traps. In modern x32 code it signals hand-written asm or a legacy compiler; in x64 \
binaries it is invariably obfuscation (dead byte or deliberate #UD lure).",
                educational_ru: "\
`into` проверяет флаг переполнения (OF) и при его установке вызывает программное \
прерывание 4. При OF=0 — нет-оп. В x32 опкод `0xCE`. \
В x64 (64-битный long mode) `0xCE` — недействительный опкод (#UD), поэтому `into` \
недоступна в современных user-mode бинарях. \
Pascal и Borland C++ использовали `into` для проверяемой арифметики. В современном x32 \
— признак рукописного asm; в x64-бинарях — обфускация (мёртвый байт или ловушка #UD).",
            },
        ),
    ),
    (
        "hlt",
        entry_t(
            Category::System,
            "Halt the CPU until the next interrupt. Ring-0 only — `#GP` in user mode.",
            "Остановить CPU до следующего прерывания. Только ring 0 — `#GP` в user mode.",
            super::HintTiers {
                compact_en: "Halt CPU until next interrupt (ring 0 only; #GP in user mode).",
                compact_ru: "Остановить CPU до следующего прерывания (ring 0; #GP в user mode).",
                educational_en: "\
`hlt` suspends the processor in a low-power state until an unmasked interrupt or NMI \
wakes it. Privileged (CPL=0 required); in user mode raises #GP(0). \
In OS kernels `hlt` appears in the idle loop: `sti; hlt` enables interrupts then halts, \
ensuring any pending interrupt is delivered before the CPU enters the wait state. \
On SMP systems each core independently executes `hlt` in its idle thread. \
`hlt` in unexpected places (non-idle kernel paths) hints at a custom hypervisor layer.",
                educational_ru: "\
`hlt` переводит процессор в режим пониженного энергопотребления до прихода прерывания \
или NMI. Привилегированная (CPL=0); в user mode вызывает #GP(0). \
В ядрах ОС встречается в idle-цикле: `sti; hlt` разрешает прерывания и затем \
останавливается, гарантируя доставку ожидающих прерываний перед переходом в ожидание. \
В SMP каждое ядро независимо выполняет `hlt` в своём idle-потоке. \
`hlt` в нетипичных местах намекает на нестандартный слой гипервизора.",
            },
        ),
    ),
    (
        "sti",
        entry_t(
            Category::System,
            "Set Interrupt-flag — re-enable maskable interrupts (ring 0).",
            "Установить флаг прерываний — разрешить маскируемые прерывания (ring 0).",
            super::HintTiers {
                compact_en: "Set IF — re-enable maskable interrupts (ring 0 only).",
                compact_ru: "Установить IF — разрешить маскируемые прерывания (ring 0).",
                educational_en: "\
`sti` sets the Interrupt Flag (IF) in EFLAGS/RFLAGS, re-enabling delivery of maskable \
hardware interrupts. Requires CPL=0 (or IOPL=3); user mode raises #GP. \
The canonical `sti; hlt` pair in kernel idle loops ensures any pending interrupt is \
delivered immediately before the CPU halts, avoiding a race between the readiness check \
and the halt. `cli` is the counterpart — the pair brackets critical sections in interrupt \
handlers.",
                educational_ru: "\
`sti` устанавливает флаг прерываний (IF) в EFLAGS/RFLAGS, разрешая доставку маскируемых \
аппаратных прерываний. Требует CPL=0 (или IOPL=3); в user mode — #GP. \
Канонический паттерн `sti; hlt` в idle-цикле ядра: `sti` гарантирует доставку ожидающих \
прерываний сразу перед остановкой, исключая гонку между проверкой и остановкой. \
`cli` — парная инструкция; вместе обрамляют критические секции.",
            },
        ),
    ),
    (
        "cli",
        entry_t(
            Category::System,
            "Clear Interrupt-flag — disable maskable interrupts (ring 0).",
            "Сбросить флаг прерываний — запретить маскируемые прерывания (ring 0).",
            super::HintTiers {
                compact_en: "Clear IF — disable maskable interrupts (ring 0 only).",
                compact_ru: "Сбросить IF — запретить маскируемые прерывания (ring 0).",
                educational_en: "\
`cli` clears the Interrupt Flag (IF) in EFLAGS/RFLAGS, blocking delivery of maskable \
hardware interrupts until `sti` restores it. Requires CPL=0 (or IOPL=3). \
In kernel code, `cli` opens an interrupt-disabled critical section when accessing per-CPU \
data that must not be modified concurrently by an interrupt handler. \
On SMP systems `cli` only masks interrupts on the local CPU; cross-CPU atomicity still \
requires spinlocks or `lock`-prefixed RMW instructions. \
`pushf; cli` / `popf` saves and restores the full EFLAGS including IF.",
                educational_ru: "\
`cli` сбрасывает флаг прерываний (IF) в EFLAGS/RFLAGS, блокируя маскируемые прерывания \
до восстановления через `sti`. Требует CPL=0 (или IOPL=3). \
В коде ядра `cli` открывает критическую секцию с запрещёнными прерываниями — для \
per-CPU структур, которые нельзя изменять одновременно из обработчика прерывания. \
В SMP маскирует только локальное ядро; для межъядерной атомарности нужны spinlock'и \
или `lock`-префиксные RMW. `pushf; cli` / `popf` — сохранение/восстановление EFLAGS.",
            },
        ),
    ),
    (
        "lock",
        entry_t(
            Category::System,
            "LOCK prefix — make the next read-modify-write instruction atomic on the system bus. Used for `Atomic*` operations in C++/Rust on x32 and x64 alike.",
            "Префикс LOCK — сделать следующую RMW-инструкцию атомарной на системной шине. Используется для `Atomic*` в C++/Rust одинаково в x32 и x64.",
            super::HintTiers {
                compact_en: "LOCK prefix — atomic RMW on system bus; RFO cache-line cost.",
                compact_ru: "Префикс LOCK — атомарная RMW на системной шине; стоимость RFO.",
                educational_en: "\
`lock` is prefix byte `0xF0` that asserts bus-lock during the next RMW instruction, making \
the read-modify-write appear atomic to all processors. Valid only before: `bts`, `btr`, \
`btc`, `xadd`, `xchg`, `cmpxchg`, `cmpxchg8b`, `inc`, `dec`, `add`, `sub`, `adc`, `sbb`, \
`and`, `or`, `xor`, `not`, `neg`. On modern MESI-coherent CPUs the bus is not physically \
locked; instead the CPU acquires exclusive ownership (RFO — Read For Ownership) of the \
cache line. `lock xchg` and `lock cmpxchg` underlie `AtomicXxx::fetch_add` and \
`compare_exchange` in C++ and Rust.",
                educational_ru: "\
`lock` — байт-префикс `0xF0`, удерживающий сигнал блокировки шины во время следующей \
RMW-инструкции. Допустим перед: `bts`, `btr`, `btc`, `xadd`, `xchg`, `cmpxchg`, \
`cmpxchg8b`, `inc`, `dec`, `add`, `sub`, `adc`, `sbb`, `and`, `or`, `xor`, `not`, `neg`. \
На современных CPU с MESI физической блокировки шины нет: CPU захватывает эксклюзивное \
владение кэш-линией (RFO). `lock xchg` и `lock cmpxchg` лежат в основе \
`AtomicXxx::fetch_add` и `compare_exchange` в C++ и Rust.",
            },
        ),
    ),
    (
        "pause",
        entry_t(
            Category::System,
            "Hint to spin-wait loops — improves SMT efficiency and saves power; mandatory in well-written `while busy {}` loops.",
            "Подсказка в spin-циклах — повышает эффективность SMT и экономит питание; обязательна в правильных `while busy {}`.",
            super::HintTiers {
                compact_en: "Spin-wait hint for tight CAS loops; reduces SMT contention.",
                compact_ru: "Подсказка для CAS-циклов; снижает конкуренцию SMT, экономит питание.",
                educational_en: "\
`pause` is a 2-byte NOP (`F3 90`) with microarchitectural semantics: it hints to the CPU \
that the current thread is in a spin-wait loop. \
Without `pause`, a tight spin loop saturates the reorder buffer (ROB) with speculative \
iterations; when the lock is released the pipeline must flush all mispredicted loads, \
adding latency. `pause` serialises the pipeline slightly, reducing power and letting the \
sibling SMT thread use more execution resources. \
All well-written spinlocks (`std::sync::Mutex` spin phase, Linux `cpu_relax()`, \
Windows `YieldProcessor()`) emit `pause` in their retry loops.",
                educational_ru: "\
`pause` — двухбайтный NOP (`F3 90`) с микроархитектурной семантикой: подсказывает CPU, \
что поток выполняет spin-wait цикл. \
Без `pause` плотный цикл насыщает ROB спекулятивными итерациями; при освобождении \
блокировки конвейер сбрасывает неверно предсказанные загрузки, добавляя задержку. \
`pause` слегка сериализует конвейер, снижает потребление и позволяет SMT-партнёру \
использовать больше ресурсов. Все правильные спинлоки (Linux `cpu_relax()`, \
Windows `YieldProcessor()`) испускают `pause` в петле повтора.",
            },
        ),
    ),
    (
        "cpuid",
        entry_gt(
            Category::System,
            "CPU identification — feature/version query. EAX selects the leaf, results return in EAX/EBX/ECX/EDX. Identical encoding in x32 and x64.",
            "Идентификация CPU — запрос возможностей/версии. EAX задаёт лист, ответы в EAX/EBX/ECX/EDX. Кодировка одинаковая в x32 и x64.",
            "Anti-VM / anti-hypervisor: leaf 1 ECX bit 31 = \"hypervisor present\"; leaves 0x40000000+ return vendor strings (\"VMwareVMware\", \"KVMKVMKVM\", \"Microsoft Hv\", …). Protectors check these to refuse running inside an analysis VM.",
            "Анти-VM / анти-hypervisor: лист 1 ECX бит 31 = \"hypervisor present\"; листы 0x40000000+ возвращают vendor-строки (\"VMwareVMware\", \"KVMKVMKVM\", \"Microsoft Hv\", …). Протекторы проверяют это и отказываются работать в analysis VM.",
            super::HintTiers {
                compact_en: "CPUID: EAX=leaf, ECX=subleaf; results in EAX/EBX/ECX/EDX.",
                compact_ru: "CPUID: EAX=лист, ECX=подлист; результаты в EAX/EBX/ECX/EDX.",
                educational_en: "\
`cpuid` is a serialising instruction (`0F A2`) that queries CPU features and version info. \
EAX selects the leaf; for leaves that have subleaves (e.g. leaf 4, 7, 0x0D) ECX selects \
the subleaf. Results return in EAX, EBX, ECX, EDX. \
Key leaves: 0 (max leaf + vendor string), 1 (family/model/stepping + feature bits), \
7/0 (AVX2/AVX512/SHA extensions), 0x80000001 (extended feature bits). \
Hypervisors intercept `cpuid` and can return any values — all CPUID output in a VM is \
soft and may be spoofed.",
                educational_ru: "\
`cpuid` — сериализующая инструкция (`0F A2`), запрашивающая характеристики CPU. \
EAX задаёт лист; для листов с подлистами (4, 7, 0x0D) ECX задаёт подлист. \
Результаты возвращаются в EAX, EBX, ECX, EDX. \
Ключевые листы: 0 (максимальный лист + vendor-строка), 1 (family/model/stepping + биты \
возможностей), 7/0 (AVX2/AVX512/SHA), 0x80000001 (расширенные биты). \
Гипервизоры перехватывают `cpuid` и могут возвращать любые значения — весь вывод CPUID \
в VM является программным и может быть подделан.",
            },
            super::HintTiers {
                compact_en: "Leaf 1 ECX[31]=hypervisor; 0x40000000+ = vendor string (VMware/KVM/Hyper-V).",
                compact_ru: "Лист 1 ECX[31]=гипервизор; 0x40000000+ = vendor-строка (VMware/KVM/Hyper-V).",
                educational_en: "\
Leaf 1, ECX bit 31 (\"hypervisor present\") is set by all major hypervisors to advertise \
their presence. Leaves 0x40000000 and above are the hypervisor-specific range: \
0x40000000 returns a 4-byte signature in EBX+ECX+EDX — \"VMwareVMware\" for VMware, \
\"KVMKVMKVM\" for KVM, \"Microsoft Hv\" for Hyper-V / Windows Sandbox. \
Protectors read these to detect analysis VMs and refuse to run or behave differently. \
Patching the hypervisor leaf to return zeros defeats this check.",
                educational_ru: "\
Лист 1, бит ECX[31] («hypervisor present») устанавливается всеми крупными гипервизорами. \
Листы 0x40000000 и выше — диапазон гипервизора: лист 0x40000000 возвращает 4-байтовую \
сигнатуру в EBX+ECX+EDX — \"VMwareVMware\" для VMware, \"KVMKVMKVM\" для KVM, \
\"Microsoft Hv\" для Hyper-V / Windows Sandbox. \
Протекторы читают эти значения для обнаружения аналитических VM и отказываются \
запускаться или меняют поведение. Патчинг листа гипервизора на нули обходит эту проверку.",
            },
        ),
    ),
    (
        "rdtsc",
        entry_gt(
            Category::System,
            "Read TimeStamp Counter — returns the cycle counter in EDX:EAX. Not strictly serialised on its own; pair with `lfence` if you need ordering.",
            "Прочитать счётчик тактов — результат в EDX:EAX. Сам по себе не сериализуем; для упорядочивания нужен `lfence`.",
            "Anti-debug: `rdtsc; … work …; rdtsc; sub` measures elapsed cycles. A debugger's single-step / interrupt overhead inflates the delta, so a large value reveals analysis. `rdtscp` adds an implicit barrier — same trick, slightly more reliable timing.",
            "Анти-debug: `rdtsc; … код …; rdtsc; sub` мерит разницу тактов. Single-step / прерывания отладчика её раздувают — большая дельта выдаёт анализ. `rdtscp` добавляет неявный барьер — тот же приём, чуть надёжнее.",
            super::HintTiers {
                compact_en: "Read 64-bit TSC into EDX:EAX; not serialising — pair with lfence.",
                compact_ru: "Читать 64-бит TSC в EDX:EAX; не сериализует — нужен lfence.",
                educational_en: "\
`rdtsc` reads the 64-bit Time Stamp Counter into EDX:EAX (high 32 bits in EDX, low in EAX). \
The TSC counts CPU cycles and is monotonically non-decreasing; on modern CPUs it is an \
invariant TSC (scales with the nominal frequency, not the actual P-state frequency). \
`rdtsc` is not serialising: the CPU may execute instructions before it out-of-order. \
For accurate timing use `lfence; rdtsc` or the serialising `rdtscp` (`0F 01 F9`, also \
returns the TSC auxiliary register in ECX). \
In virtualised environments the TSC may be offset or scaled by the hypervisor.",
                educational_ru: "\
`rdtsc` читает 64-битный Time Stamp Counter в EDX:EAX (старшие 32 бита в EDX, младшие \
в EAX). TSC считает такты CPU и монотонно неубывает; на современных CPU это инвариантный \
TSC (масштабируется по номинальной частоте, а не текущей P-state). \
`rdtsc` не сериализует: CPU может выполнять инструкции перед ним не по порядку. \
Для точного измерения используйте `lfence; rdtsc` или сериализующий `rdtscp` (`0F 01 F9`, \
также возвращает вспомогательный регистр TSC в ECX). \
В виртуализированных средах TSC может быть смещён или масштабирован гипервизором.",
            },
            super::HintTiers {
                compact_en: "TSC delta timing: large delta under single-step reveals debugger presence.",
                compact_ru: "Разница TSC: большая дельта при single-step выдаёт отладчик.",
                educational_en: "\
`rdtsc; <work>; rdtsc; sub` measures the elapsed cycles. A debugger's single-step or \
breakpoint overhead adds thousands of cycles, inflating the delta well above the expected \
value. Protectors compare the delta to a threshold; if exceeded, they assume a debugger is \
present and abort or alter behaviour. `rdtscp` is a stronger variant (implicit serialisation \
barrier), making the measurement harder to defeat by reordering. \
Countermeasure: patch `rdtsc` to `xor edx,edx; xor eax,eax` or use a kernel driver to \
virtualise TSC reads.",
                educational_ru: "\
`rdtsc; <код>; rdtsc; sub` измеряет прошедшие такты. Одиночный шаг или прерывание \
отладчика добавляют тысячи тактов, раздувая дельту выше ожидаемого порога. \
Протекторы сравнивают дельту с пороговым значением; при превышении предполагают \
наличие отладчика и прерывают работу или меняют поведение. `rdtscp` — более стойкий \
вариант (неявный барьер сериализации), затрудняющий обход через переупорядочивание. \
Контрмера: патч `rdtsc` → `xor edx,edx; xor eax,eax` или драйвер ядра для \
виртуализации чтений TSC.",
            },
        ),
    ),
    (
        "rdrand",
        entry_t(
            Category::System,
            "Read hardware random number — CF=1 on success. Slower than software PRNGs; rarely seen in hot paths.",
            "Чтение аппаратного случайного числа — CF=1 при успехе. Медленнее программного PRNG; редко в hot path.",
            super::HintTiers {
                compact_en: "Read DRNG entropy into register; CF=1 success, CF=0 retry.",
                compact_ru: "Читать аппаратную энтропию DRNG в регистр; CF=1 успех, CF=0 повтор.",
                educational_en: "\
`rdrand` reads a hardware-generated random number from Intel's on-die DRNG (Digital \
Random Number Generator) into the destination register (16 / 32 / 64-bit). \
CF=1 means a valid sample was available; CF=0 means the entropy pool was temporarily \
exhausted — the canonical retry pattern is `rdrand reg; jnc $-2`. \
The DRNG sources entropy from a thermal-noise amplifier but the instruction costs \
~50-100 cycles, far slower than software PRNGs. \
Used for seeding CSPRNGs, key generation, and nonce production in cryptographic code.",
                educational_ru: "\
`rdrand` читает аппаратно-сгенерированное случайное число из DRNG Intel (Digital Random \
Number Generator) в регистр-назначение (16 / 32 / 64 бита). \
CF=1 — выборка доступна; CF=0 — пул энтропии временно исчерпан; канонический повтор: \
`rdrand reg; jnc $-2`. \
DRNG получает энтропию от усилителя теплового шума, но инструкция стоит ~50-100 тактов — \
на порядки медленнее программных PRNG. \
Применяется для засева CSPRNG, генерации ключей и nonce в криптографическом коде.",
            },
        ),
    ),
    // ── Conditional set / move ───────────────────────────────────────────
    (
        "setz",
        entry_t(
            Category::ConditionalMove,
            "Set byte if ZF=1, else clear — turns the equality flag into a 0/1 byte without branching.",
            "Установить байт если ZF=1, иначе обнулить — превращает флаг равенства в 0/1 без перехода.",
            super::HintTiers {
                compact_en: "Set byte to 1 if ZF=1, else 0; branchless boolean from equal.",
                compact_ru: "Установить байт в 1 если ZF=1, иначе 0; булево без ветвления.",
                educational_en: "\
`setz dst` writes 1 to the low byte of `dst` if ZF=1, else 0; upper bits of the register \
are NOT modified (use `movzx` to widen to 32/64 bits). Synonym: `sete`. \
Canonical branchless boolean: `cmp a, b; setz al; movzx eax, al` yields 1 if a==b, 0 otherwise. \
Compilers emit `setz`/`sete` for `(a == b) as u8` or `(int)(a == b)` patterns. \
The destination must be byte-addressable (low byte of a register or memory).",
                educational_ru: "\
`setz dst` записывает 1 в младший байт `dst`, если ZF=1, иначе 0; старшие биты \
NE изменяются (используйте `movzx` для расширения до 32/64 бит). Синоним: `sete`. \
Канонический бесветвевой булев: `cmp a, b; setz al; movzx eax, al` — 1 если a==b, иначе 0. \
Компиляторы генерируют `setz`/`sete` для `(a == b) as u8` или `(int)(a == b)`. \
Приёмник должен быть побайтово адресуемым.",
            },
        ),
    ),
    (
        "sete",
        entry_t(
            Category::ConditionalMove,
            "Set byte if Equal — synonym of `setz`.",
            "Установить байт если равно — синоним `setz`.",
            super::HintTiers {
                compact_en: "Set byte to 1 if equal (ZF=1), else 0; alias for setz.",
                compact_ru: "Установить байт в 1 если равно (ZF=1), иначе 0; псевдоним setz.",
                educational_en: "\
`sete dst` is the bytecode synonym of `setz`; both write 1 if ZF=1 else 0. \
Mnemonic choice: `sete` when the prior instruction was a compare for equality; \
`setz` when emphasising the zero-flag state. \
Upper bits of the destination register are unaffected; zero-extend with `movzx` before \
use in 32/64-bit arithmetic.",
                educational_ru: "\
`sete dst` — синоним `setz`; оба записывают 1 если ZF=1, иначе 0. \
Выбор мнемоники: `sete` когда предшествовало сравнение на равенство; \
`setz` — подчёркивание состояния флага нуля. \
Старшие биты регистра-приёмника не изменяются; расширяйте через `movzx`.",
            },
        ),
    ),
    (
        "setnz",
        entry_t(
            Category::ConditionalMove,
            "Set byte if ZF=0, else clear.",
            "Установить байт если ZF=0, иначе обнулить.",
            super::HintTiers {
                compact_en: "Set byte to 1 if ZF=0 (not equal/not zero), else 0.",
                compact_ru: "Установить байт в 1 если ZF=0 (не равно/не ноль), иначе 0.",
                educational_en: "\
`setnz dst` writes 1 if ZF=0 else 0. Synonym: `setne`. \
Branchless not-equal boolean: `cmp a, b; setnz al; movzx eax, al` yields 1 if a!=b. \
Upper bits of the destination are NOT cleared; always `movzx` before widening. \
Compilers use this for `(a != b) as u8` or boolean negation of equality tests.",
                educational_ru: "\
`setnz dst` записывает 1 если ZF=0, иначе 0. Синоним: `setne`. \
Бесветвевое «не равно»: `cmp a, b; setnz al; movzx eax, al` — 1 если a!=b. \
Старшие биты приёмника НЕ обнуляются; всегда `movzx` перед расширением. \
Компиляторы используют для `(a != b) as u8` или булева отрицания.",
            },
        ),
    ),
    (
        "setne",
        entry_t(
            Category::ConditionalMove,
            "Set byte if Not Equal — synonym of `setnz`.",
            "Установить байт если не равно — синоним `setnz`.",
            super::HintTiers {
                compact_en: "Set byte to 1 if not equal (ZF=0), else 0; alias for setnz.",
                compact_ru: "Установить байт в 1 если не равно (ZF=0), иначе 0; псевдоним setnz.",
                educational_en: "\
`setne dst` is the bytecode synonym of `setnz`; both write 1 if ZF=0 else 0. \
Pattern: `cmp eax, 0; setne al` checks non-zero without branching. \
Clang lowers `(x != y)` cast to `int` as `cmp`+`setne`+`movzx`; GCC does the same. \
The result byte is 0 or 1 — safe for direct arithmetic (e.g. summing boolean predicates).",
                educational_ru: "\
`setne dst` — синоним `setnz`; оба записывают 1 если ZF=0, иначе 0. \
Паттерн: `cmp eax, 0; setne al` — ненулевое значение без ветвления. \
Clang понижает `(x != y)` в `int` через `cmp`+`setne`+`movzx`; GCC — аналогично. \
Результирующий байт 0 или 1 — безопасен для прямой арифметики.",
            },
        ),
    ),
    (
        "cmove",
        entry_t(
            Category::ConditionalMove,
            "Conditional MOVe if Equal (ZF=1) — branch-free assignment. Reads source unconditionally; that can matter for memory operands (no fault avoidance).",
            "Условный перенос если равно (ZF=1) — присваивание без перехода. Источник читается всегда; важно для операндов в памяти (нет защиты от #PF).",
            super::HintTiers {
                compact_en: "Move if ZF=1 (equal); branchless; source always read.",
                compact_ru: "Перенос если ZF=1 (равно); без ветвления; источник всегда читается.",
                educational_en: "\
`cmove dst, src` copies `src` to `dst` only when ZF=1; if ZF=0, `dst` is unmodified. \
Synonym: `cmovz`. The source operand is ALWAYS read even when the move does not happen — \
a memory source can fault even on the not-taken path (no speculation guard). \
Clang prefers `cmove` over a branch when lowering `select` where condition rate is ~50%, \
because mispredicted branches cost ~15 cycles while `cmove` has ~1-cycle latency. \
However `cmove` adds a data dependency on the old `dst` value that can lengthen the \
critical path when the branch would have been highly predictable.",
                educational_ru: "\
`cmove dst, src` копирует `src` в `dst` только при ZF=1; при ZF=0 `dst` не изменяется. \
Синоним: `cmovz`. Источник ВСЕГДА читается, даже когда перенос не происходит — \
память-источник может вызвать #PF на невыполненном пути. \
Clang предпочитает `cmove` вместо ветвления в `select` при частоте условия ~50%, \
так как промах предсказателя стоит ~15 циклов против ~1 цикла у `cmove`. \
Однако `cmove` вводит зависимость по данным от старого `dst`, \
что удлиняет критический путь при предсказуемых ветвлениях.",
            },
        ),
    ),
    (
        "cmovz",
        entry_t(
            Category::ConditionalMove,
            "Conditional MOVe if Zero — synonym of `cmove`.",
            "Условный перенос если ноль — синоним `cmove`.",
            super::HintTiers {
                compact_en: "Move if ZF=1 (zero/equal); branchless; alias for cmove.",
                compact_ru: "Перенос если ZF=1 (ноль/равно); без ветвления; псевдоним cmove.",
                educational_en: "\
`cmovz dst, src` is the bytecode synonym of `cmove`; both move when ZF=1. \
The mnemonic emphasises the zero-flag state rather than equality semantics; choice is stylistic. \
As with all CMOVcc: source always read unconditionally; destination written only on condition; \
both sides of the original if-else execute (no skip), making it prediction-friendly \
when condition rate is unpredictable.",
                educational_ru: "\
`cmovz dst, src` — синоним `cmove`; оба выполняют перенос при ZF=1. \
Мнемоника подчёркивает состояние флага нуля, а не семантику равенства; выбор стилистический. \
Как и у всех CMOVcc: источник читается безусловно; приёмник записывается только при условии; \
обе ветви исходного if-else исполняются, что удобно при непредсказуемых условиях.",
            },
        ),
    ),
    (
        "cmovne",
        entry_t(
            Category::ConditionalMove,
            "Conditional MOVe if Not Equal (ZF=0).",
            "Условный перенос если не равно (ZF=0).",
            super::HintTiers {
                compact_en: "Move if ZF=0 (not equal); branchless; source always read.",
                compact_ru: "Перенос если ZF=0 (не равно); без ветвления; источник всегда читается.",
                educational_en: "\
`cmovne dst, src` moves `src` to `dst` when ZF=0 (not equal / not zero). Synonym: `cmovnz`. \
Complement of `cmove`; together they implement a branchless ternary: \
`cmovne dst, alt; cmove dst, primary` selects between two values based on ZF. \
As with all CMOVcc, the source is always read — memory source can fault even when the \
condition is false. Clang emits `cmovne` for not-equal `select` lowering.",
                educational_ru: "\
`cmovne dst, src` переносит `src` в `dst` при ZF=0. Синоним: `cmovnz`. \
Дополнение к `cmove`; вместе реализуют бесветвевой тернар: \
`cmovne dst, alt; cmove dst, primary` выбирает по ZF. \
Источник читается всегда; источник-память может вызвать #PF даже при ложном условии. \
Clang генерирует `cmovne` для not-equal ветви в `select`.",
            },
        ),
    ),
    (
        "cmovnz",
        entry_t(
            Category::ConditionalMove,
            "Conditional MOVe if Not Zero — synonym of `cmovne`.",
            "Условный перенос если не ноль — синоним `cmovne`.",
            super::HintTiers {
                compact_en: "Move if ZF=0 (not zero/not equal); branchless; alias for cmovne.",
                compact_ru: "Перенос если ZF=0 (не ноль/не равно); без ветвления; псевдоним cmovne.",
                educational_en: "\
`cmovnz dst, src` is the bytecode synonym of `cmovne`; both move when ZF=0. \
Branchless pattern: `test eax, eax; cmovnz ebx, ecx` copies `ecx` into `ebx` only when \
`eax != 0`, without a conditional branch. \
Use when condition rate is ~50% and misprediction cost exceeds the CMOVcc latency (~1 cycle).",
                educational_ru: "\
`cmovnz dst, src` — синоним `cmovne`; оба выполняют перенос при ZF=0. \
Бесветвевой паттерн: `test eax, eax; cmovnz ebx, ecx` копирует `ecx` в `ebx` \
только когда `eax != 0`, без условного перехода. \
Используйте при частоте условия ~50% и стоимости промаха выше задержки CMOVcc (~1 цикл).",
            },
        ),
    ),
    // ── Misc ─────────────────────────────────────────────────────────────
    (
        "nop",
        entry_gt(
            Category::Misc,
            "No-OPeration — used for alignment padding and hot-patch space. Multi-byte forms exist (0F 1F …) for longer pads.",
            "Пустая инструкция — выравнивание и место под hot-patch. Есть многобайтные формы (0F 1F …) для длинных пропусков.",
            "Mutators inject NOP-equivalent sequences (`xchg eax, eax`, `lea reg, [reg+0]`, `mov reg, reg`, `rol reg, 0`) to inflate code without changing behaviour. A long stretch of \"different\" instructions that all read like NOPs is a strong obfuscation signal.",
            "Мутаторы вставляют NOP-эквиваленты (`xchg eax, eax`, `lea reg, [reg+0]`, `mov reg, reg`, `rol reg, 0`) чтобы раздуть код без смены поведения. Длинная серия \"разных\" инструкций, фактически = NOP — сильный сигнал обфускации.",
            super::HintTiers {
                compact_en: "NOP (0x90 = xchg eax,eax); multi-byte `0F 1F` pads for alignment.",
                compact_ru: "NOP (0x90 = xchg eax,eax); многобайтный `0F 1F` для выравнивания.",
                educational_en: "\
The 1-byte `nop` is opcode `0x90`, which is actually the encoding of `xchg eax, eax` — \
a historical accident that is now architecturally defined as a no-op on all x86 CPUs. \
Multi-byte NOPs (`0F 1F /0` + ModRM + optional SIB + displacement) fill 2-to-9 byte gaps \
without wasting decode bandwidth: the CPU treats them as a single micro-op that does nothing. \
Compilers insert NOPs for: (1) function alignment to cache-line / branch-predictor \
boundaries, (2) hot-patch space (1–5 bytes before a call that MSVC can replace at runtime), \
and (3) loop padding to avoid decode stalls.",
                educational_ru: "\
Однобайтный `nop` — опкод `0x90`, который исторически является кодировкой `xchg eax, eax` \
— архитектурно определён как нет-оп на всех x86 CPU. \
Многобайтные NOP (`0F 1F /0` + ModRM + опциональные SIB и смещение) заполняют зазоры \
в 2-9 байт без потери полосы декодирования: CPU обрабатывает их как одну микрооперацию \
без действия. \
Компиляторы вставляют NOP для: (1) выравнивания функций к границам кэш-линии / \
предсказателя переходов, (2) пространства для hot-patch (MSVC), (3) заполнения \
циклов для предотвращения задержек декодирования.",
            },
            super::HintTiers {
                compact_en: "NOP-equivalent sequences (`xchg eax,eax`, `lea r,[r+0]`) signal mutator obfuscation.",
                compact_ru: "NOP-эквиваленты (`xchg eax,eax`, `lea r,[r+0]`) — признак мутаторной обфускации.",
                educational_en: "\
Obfuscating mutators replace genuine NOPs with semantically equivalent but syntactically \
varied instructions: `xchg eax, eax` (the canonical `0x90` NOP), `lea reg, [reg+0]` \
(flag-free add-zero), `mov reg, reg` (identity copy), `rol reg, 0` (rotate by zero). \
A long run of such \"different\" instructions that each leave all outputs unchanged is a \
reliable obfuscation signal — taint-track the outputs to confirm they are all dead.",
                educational_ru: "\
Обфусцирующие мутаторы заменяют настоящие NOP семантически эквивалентными, но \
синтаксически разнообразными инструкциями: `xchg eax, eax` (канонический `0x90`), \
`lea reg, [reg+0]` (прибавление нуля без флагов), `mov reg, reg` (копирование самого \
себя), `rol reg, 0` (поворот на ноль). \
Длинная серия таких «разных» инструкций, каждая из которых не меняет выходы, — \
надёжный сигнал обфускации; отслеживайте taint выходов для подтверждения мёртвого кода.",
            },
        ),
    ),
    (
        "ud2",
        entry_t(
            Category::Misc,
            "Undefined Instruction — guaranteed to raise `#UD`. Compilers emit it after unreachable code or trap intrinsics (Rust's `panic!` lands here in release).",
            "Неопределённая инструкция — гарантированно вызывает `#UD`. Компиляторы ставят её после unreachable / trap (Rust `panic!` в release заканчивается здесь).",
            super::HintTiers {
                compact_en: "Guaranteed #UD (0F 0B) — compiler unreachable / panic marker.",
                compact_ru: "Гарантированный #UD (0F 0B) — маркер unreachable / panic компилятора.",
                educational_en: "\
`ud2` (opcode `0F 0B`) is the architecturally guaranteed undefined instruction: the Intel \
SDM explicitly promises it will always raise #UD (Invalid Opcode exception) on all past \
and future processors. \
Compilers emit `ud2` after truly unreachable code: GCC / Clang after \
`__builtin_unreachable()`, Rust after `panic!` in release mode (where the panic handler \
aborts without unwinding), and LLVM after `llvm.trap`. \
The Linux kernel's `BUG_ON()` macro expands to `ud2` on x86. \
`ud2` mid-function in optimised code signals either a dead post-panic path or deliberate \
anti-analysis padding — it halts naive emulators and JIT tracers.",
                educational_ru: "\
`ud2` (опкод `0F 0B`) — архитектурно гарантированная неопределённая инструкция: \
Intel SDM прямо обещает, что она всегда вызывает #UD (Invalid Opcode) на всех \
процессорах. \
Компиляторы испускают `ud2` после безусловно недостижимого кода: GCC / Clang после \
`__builtin_unreachable()`, Rust после `panic!` в release (без раскрутки стека), \
LLVM после `llvm.trap`. Макрос `BUG_ON()` в ядре Linux раскрывается в `ud2`. \
`ud2` в середине функции — либо мёртвый путь после паники, либо намеренный \
антиотладочный наполнитель, останавливающий наивные эмуляторы и JIT-трассировщики.",
            },
        ),
    ),
    (
        "prefetch",
        entry_t(
            Category::Misc,
            "Hint the CPU to fetch a cache line — speculative; never faults on a bad address.",
            "Подсказка CPU подгрузить кэш-линию — спекулятивно; не падает при плохом адресе.",
            super::HintTiers {
                compact_en: "Prefetch hint: bring cache line to Ln; never faults on bad address.",
                compact_ru: "Подсказка prefetch: принести кэш-линию в Ln; не падает на bad addr.",
                educational_en: "\
`prefetch` and its variants (`prefetcht0` L1/L2/L3, `prefetcht1` L2/L3, `prefetcht2` L3, \
`prefetchnta` non-temporal) hint the CPU to speculatively load the target cache line. \
The instruction is purely advisory — the processor may ignore it, and it never raises a \
fault or exception regardless of address validity. \
Typical use: in a loop processing element `i`, issue `prefetch [ptr + N*stride]` so \
element `i+N` is warm in cache when needed. \
Over-aggressive or mispredicted prefetches cause cache pollution and can degrade \
performance.",
                educational_ru: "\
`prefetch` и варианты (`prefetcht0` L1/L2/L3, `prefetcht1` L2/L3, `prefetcht2` L3, \
`prefetchnta` non-temporal) подсказывают CPU спекулятивно загрузить целевую кэш-линию. \
Носит чисто рекомендательный характер — процессор может проигнорировать, и никогда \
не вызывает исключений, независимо от корректности адреса. \
Типичное применение: при обработке элемента `i` выдать `prefetch [ptr + N*stride]`, \
чтобы элемент `i+N` был в кэше заранее. \
Избыточные или неверные prefetch засоряют кэш и снижают производительность.",
            },
        ),
    ),
    (
        "xlat",
        entry_t(
            Category::Misc,
            "Table lookup: AL = [(R/E)BX + AL]. Holdover from the 8086 era; rarely emitted by modern compilers — its appearance in modern code usually means handwritten asm or a niche obfuscator.",
            "Поиск в таблице: AL = [(R/E)BX + AL]. Реликт эпохи 8086; компиляторы почти не используют — её появление в современном коде обычно означает ручной asm или нишевый обфускатор.",
            super::HintTiers {
                compact_en: "Table lookup: AL = DS:[(R/E)BX + AL]; 8086-era holdover.",
                compact_ru: "Поиск в таблице: AL = DS:[(R/E)BX + AL]; реликт эпохи 8086.",
                educational_en: "\
`xlat` (also `xlatb`) performs a single-byte table lookup: reads the byte at address \
DS:BX + AL (x32: DS:EBX + AL; x64: RBX + AL) and stores it back into AL, replacing the \
original index. No flags are modified. \
The instruction is a relic of the 8086 era, designed for substitution-cipher tables and \
character translation (`tolower`, code-page conversion). \
Modern compilers never emit `xlat` — `movzx eax, byte [rbx + rax]` is faster on all \
microarchitectures and supports 32/64-bit base registers. \
`xlat` in modern binaries signals hand-written asm, legacy code, or an obfuscator \
exploiting obscure single-byte opcodes.",
                educational_ru: "\
`xlat` (также `xlatb`) — однобайтовый поиск в таблице: читает байт по адресу \
DS:BX + AL (x32: DS:EBX + AL; x64: RBX + AL) и записывает его обратно в AL, \
заменяя исходный индекс. Флаги не меняются. \
Реликт эпохи 8086, предназначавшийся для таблиц подстановочного шифра и преобразования \
символов (`tolower`, code-page). Современные компиляторы `xlat` не генерируют — \
`movzx eax, byte [rbx + rax]` быстрее и поддерживает 32/64-битные регистры. \
`xlat` в современных бинарях — рукописный asm, унаследованный код или обфускатор.",
            },
        ),
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_case_insensitive() {
        assert!(lookup("MOV").is_some());
        assert!(lookup("mov").is_some());
        assert!(lookup("Mov").is_some());
        assert!(lookup("  mov  ").is_some());
    }

    #[test]
    fn lookup_unknown_returns_none() {
        assert!(lookup("xyzzy").is_none());
        assert!(lookup("").is_none());
        assert!(lookup("   ").is_none());
    }

    #[test]
    fn explain_localises() {
        let en = explain("mov", Locale::En).unwrap();
        let ru = explain("mov", Locale::Ru).unwrap();
        assert_ne!(en, ru);
        assert!(en.starts_with("Copy"));
        assert!(ru.starts_with("Скопировать"));
    }

    #[test]
    fn explain_unknown_returns_none() {
        assert!(explain("madeup", Locale::En).is_none());
        assert!(explain("madeup", Locale::Ru).is_none());
    }

    #[test]
    fn descriptions_are_terse() {
        // Tooltip lines wrap awkwardly past ~280 chars; lock that as a soft cap
        // so future entries stay readable. Dual-mode descriptions (x32 + x64
        // notes) need the headroom over the 200-char baseline.
        for (mnemonic, info) in MNEMONICS {
            assert!(
                info.en.chars().count() <= 320,
                "EN description for `{mnemonic}` is too long ({} chars)",
                info.en.chars().count(),
            );
            assert!(
                info.ru.chars().count() <= 320,
                "RU description for `{mnemonic}` is too long ({} chars)",
                info.ru.chars().count(),
            );
            if let Some(g) = info.gotcha_en {
                assert!(
                    g.chars().count() <= 360,
                    "EN gotcha for `{mnemonic}` too long"
                );
            }
            if let Some(g) = info.gotcha_ru {
                assert!(
                    g.chars().count() <= 360,
                    "RU gotcha for `{mnemonic}` too long"
                );
            }
        }
    }

    #[test]
    fn every_mnemonic_entry_has_authored_description_tiers() {
        // Catalogue-completeness guard: every catalogue entry must
        // have non-empty Compact + Educational description tier
        // strings in both locales. The fallback in `description_for`
        // would silently mask an empty tier; this test surfaces
        // un-authored entries instead.
        //
        // Soft length guidelines (warn, don't fail):
        // - Compact: ≤ ~70 chars (telegraphic).
        // - Educational: 100..=1500 chars (3-5 sentences typical).
        for (mnemonic, info) in MNEMONICS {
            let t = &info.description_tiers;
            assert!(
                !t.compact_en.is_empty(),
                "mnemonic `{mnemonic}`: description compact_en empty"
            );
            assert!(
                !t.compact_ru.is_empty(),
                "mnemonic `{mnemonic}`: description compact_ru empty"
            );
            assert!(
                !t.educational_en.is_empty(),
                "mnemonic `{mnemonic}`: description educational_en empty"
            );
            assert!(
                !t.educational_ru.is_empty(),
                "mnemonic `{mnemonic}`: description educational_ru empty"
            );
            // Compact length sanity. Empirically, RU compact strings
            // run ~20% longer than EN; 90 chars accommodates RU
            // expansion while still catching wildly long entries.
            // The authoring target is ≤ 60 chars; this is the hard
            // cap, not the goal.
            assert!(
                t.compact_en.chars().count() <= 90,
                "mnemonic `{mnemonic}`: compact_en {} chars exceeds 90",
                t.compact_en.chars().count()
            );
            assert!(
                t.compact_ru.chars().count() <= 90,
                "mnemonic `{mnemonic}`: compact_ru {} chars exceeds 90",
                t.compact_ru.chars().count()
            );
        }
    }

    #[test]
    fn every_gotcha_entry_has_authored_tier_strings() {
        // Whenever a mnemonic has a Standard-tier gotcha, its
        // `gotcha_tiers` must carry authored Compact + Educational
        // variants. Entries without a gotcha (gotcha_en = None) are
        // skipped — `HintTiers::EMPTY` is the correct state for them.
        for (mnemonic, info) in MNEMONICS {
            if info.gotcha_en.is_none() && info.gotcha_ru.is_none() {
                continue;
            }
            let t = &info.gotcha_tiers;
            assert!(
                !t.compact_en.is_empty(),
                "mnemonic `{mnemonic}`: gotcha compact_en empty"
            );
            assert!(
                !t.compact_ru.is_empty(),
                "mnemonic `{mnemonic}`: gotcha compact_ru empty"
            );
            assert!(
                !t.educational_en.is_empty(),
                "mnemonic `{mnemonic}`: gotcha educational_en empty"
            );
            assert!(
                !t.educational_ru.is_empty(),
                "mnemonic `{mnemonic}`: gotcha educational_ru empty"
            );
        }
    }

    #[test]
    fn flow_control_jcc_family_present() {
        // Smoke-test the conditional-jump family — every entry must
        // reference a flag (CF / ZF / SF / OF / PF) so the user sees
        // *why* the branch is taken, not just the synonym.
        for jcc in [
            "je", "jne", "jl", "jle", "jg", "jge", "jb", "jbe", "ja", "jae", "js", "jns", "jo",
            "jno", "jp", "jnp",
        ] {
            let info = lookup(jcc).unwrap_or_else(|| panic!("missing Jcc entry: {jcc}"));
            let en = info.en;
            assert!(
                en.contains("CF")
                    || en.contains("ZF")
                    || en.contains("SF")
                    || en.contains("OF")
                    || en.contains("PF"),
                "Jcc `{jcc}` must mention a flag in its EN description, got: {en}",
            );
        }
    }

    #[test]
    fn key_anti_re_mnemonics_carry_gotchas() {
        // The whole point of the gotcha column is to flag the mnemonics
        // protectors / mutators / anti-debug love. Lock the canonical set
        // so a future "compact this catalogue" pass doesn't strip them.
        for m in [
            "rdtsc", "cpuid", "int", "pushf", "popf", "pushfq", "popfq", "xor", "rol", "nop",
            "lea", "jmp", "call", "ret", "div", "push", "xchg", "mov", "inc", "dec", "sbb", "test",
            "enter",
        ] {
            let info = lookup(m).unwrap_or_else(|| panic!("missing entry: {m}"));
            assert!(
                info.gotcha_en.is_some() && info.gotcha_ru.is_some(),
                "anti-RE mnemonic `{m}` must have both EN and RU gotcha lines",
            );
        }
    }

    #[test]
    fn dual_mode_x32_x64_coverage() {
        // Spot-check that mnemonics whose semantics differ across 32-bit
        // and 64-bit modes mention both — the catalogue's "dual-mode
        // cinematic" promise.
        for (mnemonic, regs) in [
            ("push", &["ESP", "RSP"][..]),
            ("pop", &["ESP", "RSP"][..]),
            ("call", &["EIP", "RIP"][..]),
            ("ret", &["EIP", "RIP"][..]),
            ("syscall", &["x64"][..]), // x64-only — must say so
            ("movsxd", &["x64"][..]),  // x64-only
            ("cqo", &["x64"][..]),     // x64-only
            ("into", &["x32"][..]),    // x32-only
        ] {
            let info = lookup(mnemonic).unwrap();
            for token in regs {
                assert!(
                    info.en.contains(token),
                    "EN description of `{mnemonic}` should mention `{token}`, got: {}",
                    info.en,
                );
                assert!(
                    info.ru.contains(token),
                    "RU description of `{mnemonic}` should mention `{token}`, got: {}",
                    info.ru,
                );
            }
        }
    }
}
