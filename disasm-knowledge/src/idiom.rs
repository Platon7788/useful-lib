//! Multi-instruction idiom detector for the educational tooltip.
//!
//! Single-instruction explanations live in [`super::mnemonic`]; this
//! module recognises **patterns across neighbouring instructions** —
//! prologue / epilogue / NULL-check / get-IP / etc. — and turns them
//! into a one-line plain-language hint that augments the per-opcode
//! description in the hover tooltip.
//!
//! The detector runs against [`InstructionContext`], a thin view of
//! the previous, current, and next instruction the host collects
//! from its decoder / data source. All matches are best-effort and
//! pure — no side effects, no allocation beyond the returned
//! `&'static str`.

use crate::i18n::Locale;

/// View of an instruction with its immediate neighbours, just enough
/// to recognise short idioms (1- to 3-instruction patterns).
///
/// Renderers populate this from the visible instruction window; the
/// detector below treats `prev` / `next` as `None` near the edges.
pub struct InstructionContext<'a> {
    /// Previous instruction's mnemonic + operands, lower-cased
    /// already (callers should pass the raw forms; the detector
    /// does its own `eq_ignore_ascii_case`-style comparisons).
    pub prev: Option<(&'a str, &'a str)>,
    /// Current instruction's mnemonic + operand string.
    pub current: (&'a str, &'a str),
    /// Next instruction's mnemonic + operands.
    pub next: Option<(&'a str, &'a str)>,
}

/// One detected idiom. Locale-aware text comes from
/// [`Idiom::description`] (uses the catalogue's `Standard` wording) or
/// [`Idiom::description_for`] (verbosity-aware with `Compact` /
/// `Educational` fallback to `Standard`).
#[derive(Debug, Clone, Copy)]
pub struct Idiom {
    /// English single-line description (Standard tier — the default
    /// wording the catalogue shipped with through v0.11.x).
    pub en: &'static str,
    /// Russian single-line description (Standard tier).
    pub ru: &'static str,
    /// Compact / Educational tier strings — `..HintTiers::EMPTY` is
    /// the backwards-compatible default for entries that haven't
    /// been tier-expanded yet (they fall back to `Standard`).
    pub tiers: super::HintTiers,
}

impl Idiom {
    /// Locale-appropriate description at the `Standard` tier — the
    /// pre-verbosity-system default. Kept stable for downstream
    /// callers that haven't adopted [`Self::description_for`].
    #[inline]
    #[must_use]
    pub fn description(&self, locale: Locale) -> &'static str {
        match locale {
            Locale::En => self.en,
            Locale::Ru => self.ru,
        }
    }

    /// Locale + verbosity-aware description. Picks the tier-string
    /// for the requested `verbosity`, falling back to `Standard`
    /// when a `Compact` / `Educational` variant hasn't been
    /// authored yet for this entry.
    #[inline]
    #[must_use]
    pub fn description_for(&self, locale: Locale, verbosity: super::HintVerbosity) -> &'static str {
        super::hint_verbosity::pick(&self.tiers, self.en, self.ru, locale, verbosity)
    }
}

/// Run every recogniser against `ctx`. Returns the first match —
/// recognisers are ordered by specificity (most specific first) so
/// e.g. a `xor reg, reg` zeroing idiom wins over a generic "XOR" hit.
#[must_use]
pub fn detect(ctx: &InstructionContext<'_>) -> Option<Idiom> {
    let (mnemonic, operands) = ctx.current;
    let m = mnemonic.trim();
    let op = operands.trim();

    // ── 1. Function prologue / epilogue ─────────────────────────────────
    // `push rbp; mov rbp, rsp` (x64) or `push ebp; mov ebp, esp` (x32).
    if eq(m, "push")
        && let Some((next_m, next_op)) = ctx.next
        && eq(next_m, "mov")
        && (eq(op, "rbp") || eq(op, "ebp"))
        && (contains_pair(next_op, "rbp", "rsp") || contains_pair(next_op, "ebp", "esp"))
    {
        return Some(IDIOM_PROLOGUE);
    }
    // `mov rbp, rsp` standing alone right after a `push rbp` we just
    // saw → still part of the prologue.
    if eq(m, "mov")
        && let Some((prev_m, prev_op)) = ctx.prev
        && eq(prev_m, "push")
        && (eq(prev_op, "rbp") || eq(prev_op, "ebp"))
        && (contains_pair(op, "rbp", "rsp") || contains_pair(op, "ebp", "esp"))
    {
        return Some(IDIOM_PROLOGUE);
    }
    // `leave; ret` epilogue.
    if eq(m, "leave")
        && let Some((next_m, _)) = ctx.next
        && (eq(next_m, "ret") || eq(next_m, "retn"))
    {
        return Some(IDIOM_EPILOGUE_LEAVE_RET);
    }
    // `pop rbp; ret` epilogue (compilers usually emit this instead of `leave; ret`).
    if (eq(m, "pop") && (eq(op, "rbp") || eq(op, "ebp")))
        && let Some((next_m, _)) = ctx.next
        && (eq(next_m, "ret") || eq(next_m, "retn"))
    {
        return Some(IDIOM_EPILOGUE_POP_RET);
    }

    // ── 2. Stack frame allocation / cleanup ─────────────────────────────
    // `sub rsp, N` / `sub esp, N` — local variable space.
    if eq(m, "sub") && (starts_with_reg(op, "rsp") || starts_with_reg(op, "esp")) {
        return Some(IDIOM_STACK_ALLOC);
    }
    // `add rsp, N` / `add esp, N` — local variable cleanup before ret.
    if eq(m, "add") && (starts_with_reg(op, "rsp") || starts_with_reg(op, "esp")) {
        return Some(IDIOM_STACK_FREE);
    }

    // ── 3. Idiomatic register zeroing ──────────────────────────────────
    // `xor reg, reg` with both operands the same register.
    if eq(m, "xor")
        && let Some((a, b)) = split_two_operands(op)
        && eq(a, b)
    {
        return Some(IDIOM_ZERO_REG);
    }

    // ── 4. NULL / non-NULL check ───────────────────────────────────────
    // `test reg, reg` — sets ZF based on whether `reg` is zero.
    if eq(m, "test")
        && let Some((a, b)) = split_two_operands(op)
        && eq(a, b)
    {
        return Some(IDIOM_NULL_CHECK);
    }

    // ── 5. Compare-and-branch idioms ───────────────────────────────────
    // `cmp …; jcc …` is the canonical equality / order check.
    if eq(m, "cmp")
        && let Some((next_m, _)) = ctx.next
        && is_jcc(next_m)
    {
        return Some(IDIOM_CMP_BRANCH);
    }
    // Symmetric: `jcc …` immediately after a `cmp` we just saw.
    if is_jcc(m)
        && let Some((prev_m, _)) = ctx.prev
        && (eq(prev_m, "cmp") || eq(prev_m, "test"))
    {
        return Some(IDIOM_CMP_BRANCH);
    }

    // ── 6. Get-IP idiom (x32 PIC) ──────────────────────────────────────
    // `call $+5` followed by `pop reg` — classic position-independent
    // code trick to learn EIP.
    if eq(m, "call") && (op.contains("$+5") || op.contains("+ 5")) {
        return Some(IDIOM_GET_IP);
    }

    // ── 7. Branch-free -1/0 mask via SBB ───────────────────────────────
    // `sbb reg, reg` produces -1 if CF=1 else 0.
    if eq(m, "sbb")
        && let Some((a, b)) = split_two_operands(op)
        && eq(a, b)
    {
        return Some(IDIOM_SBB_MASK);
    }

    // ── 8. ROP-style gadget (`pop reg; ret`) ───────────────────────────
    if eq(m, "pop")
        && let Some((next_m, _)) = ctx.next
        && (eq(next_m, "ret") || eq(next_m, "retn"))
        && !(eq(op, "rbp") || eq(op, "ebp"))
    {
        return Some(IDIOM_ROP_GADGET);
    }

    // ── 9. `push X / call func` — argument before a call ───────────────
    if eq(m, "push")
        && let Some((next_m, _)) = ctx.next
        && eq(next_m, "call")
    {
        return Some(IDIOM_PUSH_ARG_CALL);
    }

    // ── 10. `mov reg, X / call` — argument register before a call (x64) ─
    if eq(m, "mov")
        && let Some((next_m, _)) = ctx.next
        && eq(next_m, "call")
        && let Some((dst, _)) = split_two_operands(op)
        && is_x64_arg_register(dst)
    {
        return Some(IDIOM_REG_ARG_CALL);
    }

    // ── 11. Anti-debug: rdtsc-pair timing ──────────────────────────────
    if eq(m, "rdtsc")
        && let Some((prev_m, _)) = ctx.prev
        && eq(prev_m, "rdtsc")
    {
        return Some(IDIOM_RDTSC_PAIR);
    }

    // ── 12. `int 3` debugger breakpoint ───────────────────────────────
    // Tight match on the trimmed operand only — the previous
    // `op.starts_with('3')` greedily matched `int 30`, `int 31`,
    // `int 39`, `int 3F`, etc. (audit L8).
    if eq(m, "int") {
        let t = op.trim();
        if eq(t, "3") || eq(t, "0x3") || eq(t, "03") || eq(t, "03h") || eq(t, "3h") {
            return Some(IDIOM_INT3_BP);
        }
    }
    // The `int 2D` Windows kernel debugger probe. Accept the bare
    // hex, `0x` prefix, and `h` MASM-suffix forms with case
    // insensitivity. Previously `starts_with("2D")` would also fire
    // on `int 2D0` / `int 2DE`; the trimmed exact-match form is
    // tighter without losing any real disassembler emit shape.
    if eq(m, "int") {
        let t = op.trim();
        if eq(t, "2D") || eq(t, "2Dh") || eq(t, "0x2D") {
            return Some(IDIOM_INT2D);
        }
    }

    // ── 13. `nop`-equivalent obfuscation filler ────────────────────────
    if eq(m, "lea")
        && let Some((dst, src)) = split_two_operands(op)
        && operand_is_self_lea(dst, src)
    {
        return Some(IDIOM_LEA_SELF_NOP);
    }
    if eq(m, "mov")
        && let Some((a, b)) = split_two_operands(op)
        && eq(a, b)
    {
        return Some(IDIOM_MOV_SELF_NOP);
    }
    if (eq(m, "rol") || eq(m, "ror")) && (op.ends_with(", 0") || op.ends_with(",0")) {
        return Some(IDIOM_ROTATE_BY_ZERO_NOP);
    }
    if eq(m, "xchg") && eq(op, "eax, eax") {
        return Some(IDIOM_XCHG_EAX_NOP);
    }

    None
}

// ── Catalogue ────────────────────────────────────────────────────────────────

const IDIOM_PROLOGUE: Idiom = Idiom {
    en: "Function prologue: saves the caller's frame pointer and sets up a fresh frame.",
    ru: "Пролог функции: сохраняет фрейм вызывающего и поднимает свой стек-фрейм.",
    tiers: super::HintTiers {
        compact_en: "push rbp; mov rbp, rsp — frame setup",
        compact_ru: "push rbp; mov rbp, rsp — открытие фрейма",
        educational_en: "The standard function prologue `push rbp; mov rbp, rsp` saves the caller's base pointer onto the stack, then makes RBP point to the current stack top, forming a new frame record. RBP acts as a stable anchor: local variables are addressed as [rbp-N] and passed arguments as [rbp+N] throughout the function body. Debuggers and unwinders (DWARF, Windows x64 unwind tables) rely on this chain of saved RBPs to walk the call stack. In optimised builds compilers often omit the frame pointer (`-fomit-frame-pointer` / `/Oy`); when present it signals debug or compatibility mode. Maps directly to the opening of any C/C++ non-inlined function body.",
        educational_ru: "Стандартный пролог `push rbp; mov rbp, rsp` сохраняет базовый указатель вызывающего в стек, затем устанавливает RBP на текущую вершину стека, формируя новую запись фрейма. RBP служит стабильным якорем: локальные переменные адресуются через [rbp-N], аргументы — через [rbp+N]. Отладчики и системы unwind (DWARF, Windows x64 unwind tables) используют цепочку сохранённых RBP для обхода стека вызовов. При оптимизированных сборках компиляторы часто пропускают frame pointer (`-fomit-frame-pointer` / `/Oy`); его наличие указывает на режим отладки или совместимости. Соответствует открытию любой невстраиваемой функции в C/C++.",
    },
};

const IDIOM_EPILOGUE_LEAVE_RET: Idiom = Idiom {
    en: "Function epilogue: tears down the frame and returns. `leave; ret` is a one-instruction-shorter `mov rsp, rbp; pop rbp; ret`.",
    ru: "Эпилог функции: сворачивает фрейм и возвращается. `leave; ret` короче, чем `mov rsp, rbp; pop rbp; ret`.",
    tiers: super::HintTiers {
        compact_en: "leave; ret — frame teardown + return",
        compact_ru: "leave; ret — ликвидация фрейма + возврат",
        educational_en: "`leave` is a composite instruction that executes `mov rsp, rbp` followed by `pop rbp`, restoring the stack pointer to the frame base and then recovering the caller's RBP from the stack. It was designed precisely for epilogue use and results in one fewer byte than the explicit two-instruction sequence. After `leave`, RSP points to the saved return address; `ret` pops it into RIP. Modern optimising compilers tend to prefer `pop rbp; ret` (shorter encoding when no locals were spilled), so `leave; ret` more often indicates code compiled with older toolchains, debug flags, or size-optimisation (`-Os`). In C/C++ this corresponds to the closing `}` of any framed function.",
        educational_ru: "`leave` — составная инструкция, выполняющая `mov rsp, rbp` и затем `pop rbp`: она восстанавливает указатель стека до основания фрейма и извлекает сохранённый RBP вызывающего. Специально разработана для эпилога и кодируется на один байт короче явной двухинструкционной последовательности. После `leave` RSP указывает на сохранённый адрес возврата; `ret` помещает его в RIP. Современные оптимизирующие компиляторы предпочитают `pop rbp; ret` (более короткая кодировка при отсутствии spill), поэтому `leave; ret` чаще указывает на старый тулчейн, отладочные флаги или оптимизацию по размеру (`-Os`). В C/C++ соответствует закрывающей `}` любой функции с фреймом.",
    },
};

const IDIOM_EPILOGUE_POP_RET: Idiom = Idiom {
    en: "Function epilogue: restores the caller's frame pointer and returns. Compilers prefer this over `leave; ret`.",
    ru: "Эпилог функции: восстанавливает фрейм вызывающего и возвращается. Компиляторы предпочитают это вместо `leave; ret`.",
    tiers: super::HintTiers {
        compact_en: "pop rbp; ret — restore frame ptr + return",
        compact_ru: "pop rbp; ret — восстановление frame ptr + возврат",
        educational_en: "GCC, Clang, and MSVC typically synthesise `pop rbp; ret` for the epilogue when a standard frame pointer was established at entry. The `pop rbp` recovers the saved base pointer from the top of the stack (left there by the prologue's `push rbp`) and adjusts RSP past it; `ret` then pops the return address. This sequence is preferred over `leave; ret` on 64-bit targets because the encoding is smaller and the CPU can macro-fuse it. When you see this pair the function is framed and RBP was live throughout — you can reliably backtrace through it. Maps to the closing brace of a C/C++ function that established a stack frame.",
        educational_ru: "GCC, Clang и MSVC обычно генерируют `pop rbp; ret` для эпилога при наличии стандартного frame pointer. `pop rbp` извлекает сохранённый базовый указатель с вершины стека (помещённый туда `push rbp` в прологе) и корректирует RSP; затем `ret` извлекает адрес возврата. Эта последовательность предпочтительнее `leave; ret` на 64-битных целях: кодировка короче, а CPU может макро-слить инструкции. При виде этой пары функция имела полноценный фрейм, а RBP был активен — возможен надёжный backtrace. Соответствует закрывающей скобке C/C++ функции, установившей стек-фрейм.",
    },
};

const IDIOM_STACK_ALLOC: Idiom = Idiom {
    en: "Stack-frame allocation: reserving space on the stack for local variables / spills.",
    ru: "Выделение места на стеке под локальные переменные / spill регистров.",
    tiers: super::HintTiers {
        compact_en: "sub rsp, N — reserve local stack space",
        compact_ru: "sub rsp, N — резерв места на локальном стеке",
        educational_en: "`sub rsp, N` is the standard way compilers allocate space for local variables and register spills in the current stack frame. The immediate N is typically rounded up to maintain the 16-byte (or 32-byte for AVX) stack alignment mandated by the ABI. The allocated region lies between the new RSP and the frame's RBP (or the old RSP if frame-pointer-omission is active). Each local variable occupies a slot within this region; the compiler assigns offsets statically. On Windows x64 the first 32 bytes are always reserved as the \"shadow space\" for register arguments regardless of whether locals exist. In C/C++ this instruction appears at the start of any function that has locals or callee-saved register spills.",
        educational_ru: "`sub rsp, N` — стандартный способ выделения компилятором места под локальные переменные и spill регистров в текущем стек-фрейме. Константа N обычно выровнена по 16 (или 32 для AVX) байтам согласно требованиям ABI. Выделенная область лежит между новым RSP и RBP фрейма (или старым RSP при omit-frame-pointer). Каждая локальная переменная занимает слот в этой области; компилятор статически присваивает смещения. В Windows x64 первые 32 байта всегда резервируются как \"shadow space\" для регистровых аргументов независимо от наличия локальных переменных. В C/C++ эта инструкция появляется в начале любой функции, имеющей локальные переменные или callee-saved spill.",
    },
};

const IDIOM_STACK_FREE: Idiom = Idiom {
    en: "Stack-frame cleanup: releasing local-variable space before returning.",
    ru: "Освобождение места на стеке перед возвратом из функции.",
    tiers: super::HintTiers {
        compact_en: "add rsp, N — release local stack space",
        compact_ru: "add rsp, N — освобождение локального стека",
        educational_en: "`add rsp, N` reverses the `sub rsp, N` from the prologue, collapsing the local variable area by moving the stack pointer back up. This must appear in the epilogue before `pop rbp; ret` (or `leave; ret`) to restore the correct frame layout so the saved RBP and return address are at the expected positions. If the function called other functions after adjusting RSP for alignment, the `add` must account for all adjustments. In C++ code with RAII objects, destructors are called before this instruction fires — the add marks the point where no further access to locals is safe. The immediate N must equal the N from the corresponding prologue `sub`.",
        educational_ru: "`add rsp, N` обращает `sub rsp, N` из пролога, сворачивая область локальных переменных путём перемещения указателя стека вверх. Это должно появляться в эпилоге перед `pop rbp; ret` (или `leave; ret`), чтобы корректно восстановить расположение фрейма, при котором сохранённые RBP и адрес возврата находятся на ожидаемых позициях. Если функция вызывала другие функции после выравнивания RSP, `add` должен учитывать все корректировки. В C++ с RAII-объектами деструкторы вызываются до выполнения этой инструкции — `add` отмечает точку, после которой обращение к локальным переменным небезопасно. Константа N должна совпадать с N из соответствующего `sub` в прологе.",
    },
};

const IDIOM_ZERO_REG: Idiom = Idiom {
    en: "Idiomatic zero-out (`xor reg, reg`) — shorter than `mov reg, 0` and breaks the register-rename dependency chain.",
    ru: "Идиома обнуления (`xor reg, reg`) — короче `mov reg, 0` и разрывает цепочку зависимостей в renamer.",
    tiers: super::HintTiers {
        compact_en: "xor reg, reg — zero register (2 bytes vs 5)",
        compact_ru: "xor reg, reg — обнуление регистра (2 байта vs 5)",
        educational_en: "`xor reg, reg` zeroes a register because any value XOR'd with itself is zero. Compilers universally prefer it over `mov reg, 0` because the 32-bit form (`xor eax, eax`) encodes in just 2 bytes versus 5 for the immediate-MOV, and modern x86 CPUs recognise it as a dependency-breaking idiom: the out-of-order engine can resolve it without reading the previous value, eliminating a false dependency. Writing a 32-bit register also implicitly zeroes the upper 32 bits of the 64-bit register (Intel SDM Vol.1 §3.4.1.1), so `xor eax, eax` correctly zeroes RAX on x64. In C/C++ this typically represents `int x = 0;` or returning 0 / false from a function.",
        educational_ru: "`xor reg, reg` обнуляет регистр, так как любое значение, XOR'ed само с собой, равно нулю. Компиляторы повсеместно предпочитают это `mov reg, 0`: 32-битная форма (`xor eax, eax`) кодируется в 2 байта против 5 для immediate-MOV, а современные CPU распознают это как idiom для разрыва зависимостей — движок OoO может разрешить её без чтения предыдущего значения, устраняя ложную зависимость. Запись в 32-битный регистр также неявно обнуляет старшие 32 бита 64-битного регистра (Intel SDM Vol.1 §3.4.1.1), поэтому `xor eax, eax` корректно обнуляет RAX в x64. В C/C++ обычно соответствует `int x = 0;` или возврату 0 / false из функции.",
    },
};

const IDIOM_NULL_CHECK: Idiom = Idiom {
    en: "Zero / non-zero check on a register (typically a NULL-pointer or boolean test). The next Jcc reads ZF.",
    ru: "Проверка регистра на 0 / не-0 (часто NULL-указатель или булев флаг). Следующий Jcc читает ZF.",
    tiers: super::HintTiers {
        compact_en: "test reg, reg — set ZF if reg == 0",
        compact_ru: "test reg, reg — ZF=1 если reg == 0",
        educational_en: "`test reg, reg` computes reg AND reg and discards the result, keeping only the flags: ZF is set if the register is zero, SF reflects the sign bit, and OF/CF are always cleared. It is the canonical way to check whether a register holds zero (NULL pointer, false, empty count) without disturbing the register itself. The compiler opts for this over `cmp reg, 0` because `test` is one byte shorter for 32/64-bit registers and avoids a sign-extension issue. The immediately following `je`/`jne` (or `jz`/`jnz`) branches on the result. In C/C++ this maps to `if (ptr != NULL)`, `if (!flag)`, or any `if (value)` test on an integer variable already in a register.",
        educational_ru: "`test reg, reg` вычисляет reg AND reg и отбрасывает результат, устанавливая только флаги: ZF=1 если регистр равен нулю, SF отражает знаковый бит, OF и CF всегда сбрасываются. Это канонический способ проверить, содержит ли регистр ноль (NULL-указатель, false, пустой счётчик), не трогая сам регистр. Компилятор предпочитает это `cmp reg, 0`: `test` на один байт короче для 32/64-битных регистров и не порождает проблем с sign-extension. Следующий `je`/`jne` (или `jz`/`jnz`) переходит по результату. В C/C++ соответствует `if (ptr != NULL)`, `if (!flag)` или любому `if (value)` для целочисленной переменной, уже находящейся в регистре.",
    },
};

const IDIOM_CMP_BRANCH: Idiom = Idiom {
    en: "Comparison-then-branch idiom: `cmp` (or `test`) sets the flags, the next Jcc decides which branch to take.",
    ru: "Идиома \"сравнение-и-переход\": `cmp` (или `test`) ставит флаги, следующий Jcc решает, по какой ветке идти.",
    tiers: super::HintTiers {
        compact_en: "cmp/test + Jcc — conditional branch",
        compact_ru: "cmp/test + Jcc — условный переход",
        educational_en: "The `cmp A, B` instruction computes A - B and sets OF, SF, ZF, CF, and PF from the result without storing it; `test A, B` does the same with A AND B. The immediately following conditional jump (Jcc) reads the specific flag combination that corresponds to its condition (e.g. `je` reads ZF, `jl` reads SF XOR OF, `jb` reads CF). Together this pair is the compiled form of every C/C++ `if`/`else`, `while`, `for`, or `switch` comparison. The CPU's branch predictor trains on the taken/not-taken history of the Jcc's RIP; mispredictions incur a ~15-cycle penalty on modern microarchitectures (Agner Fog, Microarchitecture manual). Look at the Jcc mnemonic to determine the comparison type and whether signed or unsigned semantics apply.",
        educational_ru: "Инструкция `cmp A, B` вычисляет A - B и устанавливает OF, SF, ZF, CF, PF без сохранения результата; `test A, B` аналогично для A AND B. Следующий за ней условный переход (Jcc) читает конкретную комбинацию флагов, соответствующую своему условию (например, `je` читает ZF, `jl` — SF XOR OF, `jb` — CF). Вместе эта пара — скомпилированная форма любого `if`/`else`, `while`, `for` или сравнения в `switch` в C/C++. Предсказатель ветвлений CPU обучается на истории taken/not-taken для RIP данного Jcc; промахи обходятся примерно в 15 циклов на современных микроархитектурах (Agner Fog, Microarchitecture manual). Анализируйте мнемонику Jcc, чтобы определить тип сравнения и применяется ли знаковая или беззнаковая семантика.",
    },
};

const IDIOM_GET_IP: Idiom = Idiom {
    en: "Get-IP idiom (x32 PIC): `call $+5` pushes the return address onto the stack so the next `pop reg` reveals the current EIP. In x64 use RIP-relative addressing instead.",
    ru: "Идиома получения IP (x32 PIC): `call $+5` кладёт адрес возврата в стек, следующий `pop reg` достаёт текущий EIP. В x64 используется RIP-relative адресация.",
    tiers: super::HintTiers {
        compact_en: "call $+5; pop reg — read EIP (x32 PIC)",
        compact_ru: "call $+5; pop reg — чтение EIP (x32 PIC)",
        educational_en: "On 32-bit x86, there is no direct way to read EIP (unlike x64's RIP-relative addressing). The classic workaround is `call $+5` — a CALL whose target is the very next instruction. CALL pushes the return address (which equals EIP+5, i.e. the address of the instruction immediately after the CALL itself) onto the stack, then jumps there. The `pop reg` that immediately follows reads that saved address into a general-purpose register, giving the code its own EIP. The value is then used to compute addresses of global data or other code relative to the loaded base — enabling position-independent code (PIC) for shared libraries or shellcode. Protectors and packers also use this pattern to locate their own bodies at runtime. In x64, `lea rax, [rip+0]` or RIP-relative data references replace this entirely.",
        educational_ru: "На 32-битном x86 нет прямого способа прочитать EIP (в отличие от RIP-relative адресации в x64). Классическое решение — `call $+5`: CALL, цель которого является следующей инструкцией. CALL кладёт адрес возврата (равный EIP+5, то есть адрес инструкции сразу после самого CALL) в стек, затем переходит туда. Следующий `pop reg` считывает этот адрес в регистр общего назначения, давая коду собственный EIP. Значение затем используется для вычисления адресов глобальных данных или кода относительно загруженной базы — это обеспечивает позиционно-независимый код (PIC) для разделяемых библиотек или шеллкода. Протекторы и упаковщики также используют этот паттерн для определения собственного местоположения во время выполнения. В x64 `lea rax, [rip+0]` или RIP-relative ссылки на данные полностью заменяют это.",
    },
};

const IDIOM_SBB_MASK: Idiom = Idiom {
    en: "Branch-free -1/0 mask: `sbb reg, reg` writes -1 if CF was 1, otherwise 0. Common after `cmp`/`test` for constant-time selection.",
    ru: "Безветвевая -1/0 маска: `sbb reg, reg` даст -1 если CF=1, иначе 0. Часто после `cmp`/`test` для constant-time выбора.",
    tiers: super::HintTiers {
        compact_en: "sbb reg, reg — CF-to-mask: -1 if CF=1 else 0",
        compact_ru: "sbb reg, reg — CF в маску: -1 если CF=1, иначе 0",
        educational_en: "`sbb reg, reg` computes reg - reg - CF. Since reg - reg is always zero, the result is simply -CF: either 0 (if CF was 0) or -1 / 0xFFFFFFFF...FF (if CF was 1, because 0 - 1 wraps to all-ones in two's complement). This gives a full-width bitmask in a single instruction with no branch. A subsequent `and` or `or` with another value then selects between two outcomes based on CF — a constant-time conditional assignment. Compilers and cryptographic libraries use this to avoid timing side-channels: the execution path is identical regardless of the condition. Preceding `cmp A, B` sets CF when A < B (unsigned), so the pattern implements \"mask = (A < B) ? -1 : 0\". Yurichev's \"RE for Beginners\" covers this in the branchless patterns chapter.",
        educational_ru: "`sbb reg, reg` вычисляет reg - reg - CF. Так как reg - reg всегда ноль, результат равен просто -CF: либо 0 (если CF был 0), либо -1 / 0xFFFFFFFF...FF (если CF был 1, потому что 0 - 1 в дополнительном коде даёт все единицы). Это даёт полноширинную битовую маску за одну инструкцию без ветвления. Последующий `and` или `or` с другим значением выбирает между двумя результатами на основе CF — условное присваивание в константном времени. Компиляторы и криптографические библиотеки используют это для устранения timing side-channel: путь исполнения одинаков независимо от условия. Предшествующий `cmp A, B` устанавливает CF при A < B (беззнаковое), поэтому паттерн реализует \"mask = (A < B) ? -1 : 0\". В книге Юричева \"RE for Beginners\" эта тема рассматривается в главе о безветвевых паттернах.",
    },
};

const IDIOM_ROP_GADGET: Idiom = Idiom {
    en: "ROP-style gadget (`pop reg; ret`) — chained by exploits to build computation out of pre-existing return points. Legitimate code uses this only for register restore in epilogues.",
    ru: "ROP-стиль гаджет (`pop reg; ret`) — эксплоиты строят из них вычисления, переходя по существующим возвратам. В легитимном коде встречается только при восстановлении регистров в эпилоге.",
    tiers: super::HintTiers {
        compact_en: "pop reg; ret — ROP gadget or epilogue restore",
        compact_ru: "pop reg; ret — ROP-гаджет или восстановление в эпилоге",
        educational_en: "Return-Oriented Programming (ROP) chains small pre-existing code sequences ending in `ret` — called gadgets — to build arbitrary computation without injecting new code, bypassing W^X/DEP. The simplest gadget is `pop reg; ret`: an attacker places a desired value on the controlled stack and jumps to this gadget address; `pop reg` loads the value into a register, then `ret` chains to the next gadget address (also on the stack). A full ROP chain can call arbitrary Windows API functions or invoke `execve` on Linux purely through gadget chaining. Legitimate compilers also emit `pop reg; ret` in multi-register epilogues when restoring callee-saved registers (e.g. `pop rbx; pop r15; ret`). Context distinguishes the two uses: in legitimate epilogues the `pop` restores a callee-saved register (RBX, R12-R15, RBP, RDI, RSI on various ABIs); in a gadget it operates on an attacker-chosen register. See Dang/Gazet/Bachaalany \"Practical Reverse Engineering\" §exploitation for detailed ROP construction.",
        educational_ru: "Return-Oriented Programming (ROP) строит вычисления из небольших уже существующих фрагментов кода, оканчивающихся `ret` — называемых гаджетами — без инжекции нового кода, обходя W^X/DEP. Простейший гаджет — `pop reg; ret`: атакующий помещает нужное значение в контролируемый стек и переходит на адрес этого гаджета; `pop reg` загружает значение в регистр, затем `ret` выполняет цепочку к следующему адресу гаджета (тоже в стеке). Полная ROP-цепочка может вызывать произвольные Windows API или `execve` на Linux исключительно через цепочку гаджетов. Легитимные компиляторы тоже генерируют `pop reg; ret` в многорегистровых эпилогах при восстановлении callee-saved регистров (например, `pop rbx; pop r15; ret`). Контекст разграничивает два случая: в легитимных эпилогах `pop` восстанавливает callee-saved регистр (RBX, R12-R15, RBP, RDI, RSI в разных ABI); в гаджете — оперирует с выбранным атакующим регистром. Подробное построение ROP см. в Dang/Gazet/Bachaalany \"Practical Reverse Engineering\", раздел эксплуатации.",
    },
};

const IDIOM_PUSH_ARG_CALL: Idiom = Idiom {
    en: "Argument-then-call (cdecl / stdcall in x32). Each `push` adds one stack-passed argument, then `call` invokes the function. The caller (cdecl) or callee (stdcall) cleans up afterwards.",
    ru: "Аргумент-затем-вызов (cdecl / stdcall в x32). Каждый `push` — один аргумент через стек, затем `call`. Очистка стека: caller (cdecl) или callee (stdcall).",
    tiers: super::HintTiers {
        compact_en: "push arg; call — x32 cdecl/stdcall argument passing",
        compact_ru: "push arg; call — x32 cdecl/stdcall передача аргумента",
        educational_en: "In 32-bit x86 calling conventions (cdecl, stdcall, fastcall partial), function arguments are passed on the stack in right-to-left order before the CALL. Each `push` decrements ESP by 4 (or 8 for 64-bit values) and writes the argument. After the CALL, the callee finds its arguments at [esp+4], [esp+8], etc. (after the return address). In cdecl the caller cleans up with `add esp, N` after the call returns; in stdcall the callee cleans via a `ret N` form. When reversing you can count the `push` instructions between the previous call or stack frame setup and the `call` to determine the number of arguments. This pattern is absent in x64 (System V or Win64), where the first 4-6 integer arguments always go in registers.",
        educational_ru: "В 32-битных соглашениях о вызовах (cdecl, stdcall, частично fastcall) аргументы функции передаются через стек в порядке справа налево перед CALL. Каждый `push` уменьшает ESP на 4 (или 8 для 64-битных значений) и записывает аргумент. После CALL вызываемая функция находит аргументы по [esp+4], [esp+8] и т.д. (после адреса возврата). В cdecl caller очищает стек через `add esp, N` после возврата; в stdcall callee очищает через форму `ret N`. При реверсинге можно подсчитать инструкции `push` между предыдущим вызовом или настройкой фрейма и данным `call`, чтобы определить количество аргументов. Этот паттерн отсутствует в x64 (System V или Win64), где первые 4-6 целочисленных аргументов всегда передаются в регистрах.",
    },
};

const IDIOM_REG_ARG_CALL: Idiom = Idiom {
    en: "Register-passed argument before a call. In x64 the first integer args go in RCX/RDX/R8/R9 (Win64) or RDI/RSI/RDX/RCX/R8/R9 (SysV); pick by target ABI.",
    ru: "Аргумент через регистр перед вызовом. В x64 первые целочисленные аргументы — в RCX/RDX/R8/R9 (Win64) или RDI/RSI/RDX/RCX/R8/R9 (SysV); зависит от ABI цели.",
    tiers: super::HintTiers {
        compact_en: "mov argReg, val; call — x64 register argument",
        compact_ru: "mov argReg, val; call — x64 аргумент в регистре",
        educational_en: "In the x64 calling conventions register arguments replace the stack-push model of 32-bit code. Win64 passes the first four integer/pointer arguments in RCX, RDX, R8, R9 (left to right); System V AMD64 ABI (Linux/macOS) uses RDI, RSI, RDX, RCX, R8, R9 for the first six. Floating-point arguments travel in XMM0-XMM3 (Win64) or XMM0-XMM7 (SysV) in parallel. When you see `mov rcx, rax` or `mov rdi, rsp` immediately before a `call`, the destination register is the first or second argument slot — the `mov` is loading the argument. Identifying which ABI applies tells you the argument order and which registers are caller-saved (volatile) vs. callee-saved (non-volatile). On Win64 the caller must also allocate 32 bytes of shadow space on the stack for the four register arguments even if they are never spilled.",
        educational_ru: "В 64-битных соглашениях о вызовах регистровые аргументы заменяют модель push-в-стек из 32-битного кода. Win64 передаёт первые четыре целочисленных/указательных аргумента в RCX, RDX, R8, R9 (слева направо); System V AMD64 ABI (Linux/macOS) использует RDI, RSI, RDX, RCX, R8, R9 для первых шести. Аргументы с плавающей запятой передаются в XMM0-XMM3 (Win64) или XMM0-XMM7 (SysV) параллельно с целочисленными. Когда вы видите `mov rcx, rax` или `mov rdi, rsp` непосредственно перед `call`, регистр-получатель является первым или вторым слотом аргумента — `mov` загружает значение аргумента. Определение применяемого ABI указывает порядок аргументов и какие регистры являются caller-saved (volatile) против callee-saved (non-volatile). В Win64 caller также обязан выделить 32 байта shadow space в стеке для четырёх регистровых аргументов, даже если они никогда не сбрасываются в память.",
    },
};

const IDIOM_RDTSC_PAIR: Idiom = Idiom {
    en: "Anti-debug timing window: a second `rdtsc` follows the first, and the difference reveals if a debugger / single-stepper inflated the interval.",
    ru: "Анти-debug замер времени: второй `rdtsc` следом за первым; разница тактов выдаёт раздутие интервала отладчиком / single-step'ом.",
    tiers: super::HintTiers {
        compact_en: "rdtsc;rdtsc — timing anti-debug check",
        compact_ru: "rdtsc;rdtsc — timing-проверка на отладчик",
        educational_en: "`rdtsc` (Read Time-Stamp Counter) loads the CPU cycle counter into EDX:EAX. A pair of `rdtsc` calls with a small code window between them measures how many cycles that window took. Under normal execution the delta is tiny (dozens to hundreds of cycles); under a software debugger with breakpoints or single-stepping the delta balloons to millions of cycles because the OS must handle debug exceptions and resume the process. The protecting code compares the delta against a threshold and takes a diverging path (crash, wrong decryption key, exit) if it is too large. This technique is documented in anti-reversing literature (e.g. \"The Art of Unpacking\" by Mark Vincent Yason). Countermeasures include patching the comparison jump, using a plugin that spoofs `rdtsc` (e.g. ScyllaHide), or running under an emulator that virtualises the TSC.",
        educational_ru: "`rdtsc` (Read Time-Stamp Counter) загружает счётчик тактов CPU в EDX:EAX. Пара вызовов `rdtsc` с небольшим кодовым окном между ними измеряет, сколько тактов заняло это окно. При нормальном исполнении дельта ничтожна (десятки-сотни тактов); при наличии программного отладчика с точками останова или single-stepping дельта раздувается до миллионов тактов, так как ОС обрабатывает исключения отладки и возобновляет процесс. Защитный код сравнивает дельту с порогом и при превышении выполняет отклоняющийся путь (крэш, неверный ключ дешифровки, выход). Методика задокументирована в антиреверсинговой литературе (например, \"The Art of Unpacking\" Марка Винсента Ясона). Контрмеры: патч условного перехода сравнения, плагин-эмулятор `rdtsc` (например, ScyllaHide) или запуск в эмуляторе, виртуализирующем TSC.",
    },
};

const IDIOM_INT3_BP: Idiom = Idiom {
    en: "`int 3` is the universal debugger software-breakpoint (one-byte 0xCC). Stand-alone uses are anti-debug probes; in normal code only debuggers patch it in.",
    ru: "`int 3` — универсальная программная точка останова отладчика (один байт 0xCC). Отдельная инструкция — анти-debug проверка; в обычном коде её ставит сам отладчик.",
    tiers: super::HintTiers {
        compact_en: "int 3 (0xCC) — SW breakpoint / anti-debug probe",
        compact_ru: "int 3 (0xCC) — программная точка останова / анти-debug",
        educational_en: "`int 3` encodes to the single byte 0xCC and raises exception vector 3 (Breakpoint). When a debugger sets a software breakpoint, it patches the target byte with 0xCC and saves the original; on the exception the debugger restores it and halts. Anti-debug code that emits a standalone `int 3` in original binary relies on the difference in how the CPU/OS handles the exception with vs. without an attached debugger: with a debugger it is caught silently and execution is diverted (revealing the debugger's presence); without one it raises an unhandled exception, so the anti-debug code can catch that exception itself (via SEH/VEH) and confirm no debugger is present. A related technique is `OutputDebugString` or `IsDebuggerPresent` checks; `int 3` is the lowest-level hardware variant. Countermeasure: use a plugin such as ScyllaHide that intercepts the exception before the debugger sees it, or NOP out the `int 3`.",
        educational_ru: "`int 3` кодируется одним байтом 0xCC и генерирует вектор исключения 3 (Breakpoint). Когда отладчик устанавливает программную точку останова, он патчит целевой байт на 0xCC, сохраняя оригинал; по исключению отладчик восстанавливает его и приостанавливает выполнение. Анти-debug код, вставляющий отдельный `int 3` в исходный бинарник, использует различие в обработке исключения с/без прикреплённого отладчика: при наличии отладчика исключение перехватывается незаметно и выполнение отклоняется (раскрывая присутствие отладчика); без него генерируется необработанное исключение, которое сам анти-debug код может перехватить через SEH/VEH и подтвердить отсутствие отладчика. Смежные техники — `OutputDebugString` или `IsDebuggerPresent`; `int 3` — аппаратный вариант самого низкого уровня. Контрмеры: использовать плагин типа ScyllaHide, перехватывающий исключение до отладчика, или замenit `int 3` на NOP.",
    },
};

const IDIOM_INT2D: Idiom = Idiom {
    en: "`int 2D` is the Windows kernel-debugger probe — execution behaves differently with vs without a kernel debugger attached, exposing the analysis environment.",
    ru: "`int 2D` — проверка на наличие kernel-отладчика Windows: поведение различается с/без отладчика, выдавая среду анализа.",
    tiers: super::HintTiers {
        compact_en: "int 2D — Windows kernel-debugger presence probe",
        compact_ru: "int 2D — проверка наличия kernel-отладчика Windows",
        educational_en: "`int 0x2D` is the Windows kernel debugger service vector (used internally by `DbgBreakPoint` / `KdBreakPoint`). Its user-mode behaviour differs depending on whether a kernel debugger (WinDbg, kd, VirtualKD) is attached to the system: with a kernel debugger, the exception is routed to the kernel and the instruction following the `int 2D` is skipped (EIP/RIP is incremented by 1); without one, the exception propagates to user-mode SEH normally. Protectors exploit this EIP skip: they read the byte after `int 2D`, and if the expected byte is missing (because EIP was advanced past it), a kernel debugger is inferred. The technique also interacts with user-mode debuggers: OllyDbg/x64dbg may or may not forward the exception, so behaviour varies. Countermeasure: patch the comparison, use a VM without a kernel debugger attached, or intercept via a KD extension.",
        educational_ru: "`int 0x2D` — вектор сервиса kernel-отладчика Windows (используется внутренне в `DbgBreakPoint` / `KdBreakPoint`). Его поведение в user-mode различается в зависимости от того, прикреплён ли kernel-отладчик (WinDbg, kd, VirtualKD): при наличии отладчика исключение маршрутизируется в ядро, и инструкция после `int 2D` пропускается (EIP/RIP увеличивается на 1); без него исключение нормально распространяется в user-mode SEH. Протекторы эксплуатируют этот пропуск EIP: они читают байт после `int 2D`, и если ожидаемый байт отсутствует (так как EIP продвинулся дальше него), делается вывод о наличии kernel-отладчика. Техника также взаимодействует с user-mode отладчиками: OllyDbg/x64dbg могут или не могут пробрасывать исключение, поэтому поведение варьируется. Контрмеры: патч сравнения, использование VM без kernel-отладчика или перехват через KD-расширение.",
    },
};

const IDIOM_LEA_SELF_NOP: Idiom = Idiom {
    en: "NOP-equivalent filler: `lea reg, [reg+0]` writes the same value back. Multi-byte form often inserted by mutators to inflate code size without changing semantics.",
    ru: "NOP-эквивалент: `lea reg, [reg+0]` записывает то же значение. Многобайтная форма часто вставляется мутаторами для раздутия кода без смены семантики.",
    tiers: super::HintTiers {
        compact_en: "lea reg, [reg+0] — multi-byte NOP filler",
        compact_ru: "lea reg, [reg+0] — многобайтный NOP-заполнитель",
        educational_en: "`lea reg, [reg+0]` computes reg + 0 = reg and stores the unchanged value back into the same register, making it semantically equivalent to a NOP. Unlike the 1-byte 0x90 NOP, `lea` with various displacement sizes and REX prefixes can encode as 3, 4, 5, 6, 7, or more bytes, allowing an obfuscator or code mutator to fill an exact number of bytes between relocated instructions without altering meaning. The Intel SDM and AMD APM define several multi-byte NOP forms, but obfuscation tools frequently reach for `lea` or `mov` variants because disassemblers present them as normal instructions rather than explicitly as NOPs, complicating automated analysis. When you see a sequence of such self-referential `lea` instructions, you are likely looking at padding between relocated code blocks or junk insertion by a packer/protector.",
        educational_ru: "`lea reg, [reg+0]` вычисляет reg + 0 = reg и сохраняет неизменённое значение обратно в тот же регистр, делая её семантически эквивалентной NOP. В отличие от однобайтного 0x90 NOP, `lea` с различными размерами смещения и REX-префиксами может кодироваться в 3, 4, 5, 6, 7 и более байт, позволяя обфускатору или мутатору кода заполнить точное количество байт между перемещёнными инструкциями без изменения смысла. Intel SDM и AMD APM определяют несколько форм многобайтных NOP, однако инструменты обфускации часто прибегают к вариантам `lea` или `mov`, потому что дизассемблеры представляют их как обычные инструкции, а не явно как NOP, что усложняет автоматизированный анализ. Когда вы видите последовательность таких самореференциальных `lea`, вероятно, вы наблюдаете паддинг между перемещёнными блоками кода или вставку мусора упаковщиком/протектором.",
    },
};

const IDIOM_MOV_SELF_NOP: Idiom = Idiom {
    en: "NOP-equivalent filler: `mov reg, reg` (same source and destination). Mutators chain these to bulk up unimportant regions.",
    ru: "NOP-эквивалент: `mov reg, reg` (источник = приёмник). Мутаторы цепляют такие, чтобы раздуть неважные участки.",
    tiers: super::HintTiers {
        compact_en: "mov reg, reg — self-move NOP filler",
        compact_ru: "mov reg, reg — самокопирование как NOP-заполнитель",
        educational_en: "`mov reg, reg` copies a register into itself — a no-op in terms of program state. However, unlike the canonical 0x90 NOP, this form is not recognised as a NOP by all analysers and does create a false data dependency: the CPU's register renamer sees a write to the destination register, which can break the dependency chain in ways the encoder intended. Obfuscators insert chains of `mov reg, reg` sequences to inflate binary size, confuse static analysers that track def-use chains, and disguise the true structure of surrounding code. The encoding is 2-3 bytes (with or without REX prefix), so the density of inflation is higher than many alternatives. Spotting a dense run of these in a region where no useful computation occurs is a strong signal of packer junk code or mutation engine output.",
        educational_ru: "`mov reg, reg` копирует регистр в себя — это no-op с точки зрения состояния программы. Однако, в отличие от канонического 0x90 NOP, данная форма не распознаётся как NOP всеми анализаторами и создаёт ложную зависимость по данным: renamer регистров CPU видит запись в регистр-получатель, что может разрывать цепочку зависимостей так, как задумано кодировщиком. Обфускаторы вставляют цепочки `mov reg, reg` для раздутия размера бинарника, запутывания статических анализаторов, отслеживающих цепочки def-use, и маскировки истинной структуры окружающего кода. Кодировка занимает 2-3 байта (с REX-префиксом или без), поэтому плотность раздутия выше, чем у многих альтернатив. Обнаружение плотной последовательности таких инструкций в области без полезных вычислений — сильный сигнал наличия мусорного кода упаковщика или вывода движка мутации.",
    },
};

const IDIOM_ROTATE_BY_ZERO_NOP: Idiom = Idiom {
    en: "NOP-equivalent filler: rotating by 0 leaves the register unchanged. A common mutator placeholder.",
    ru: "NOP-эквивалент: поворот на 0 не меняет регистр. Типичный заполнитель мутаторов.",
    tiers: super::HintTiers {
        compact_en: "rol/ror reg, 0 — rotate-by-zero NOP",
        compact_ru: "rol/ror reg, 0 — поворот на ноль как NOP",
        educational_en: "`rol reg, 0` and `ror reg, 0` rotate a register by zero bits, leaving its value and all flags unchanged — a NOP in effect. The x86 architecture technically leaves flag behaviour for a count-of-0 rotate undefined in older SDM revisions (the CPU does not modify OF/CF when the count is 0), making this a benign but unusual instruction. Mutation engines favour rotate-by-zero because it visually resembles a real cryptographic or bit-manipulation operation, causing an analyst to spend time determining the rotation count before realising it is trivial. Additionally, unlike the obvious `nop` opcode, `rol reg, 0` encodes at 3 bytes (with the immediate byte), providing a fixed-size slot for patchable junk. When reversing, note the immediate operand first: count = 0 means skip, count != 0 means genuine rotation to track.",
        educational_ru: "`rol reg, 0` и `ror reg, 0` поворачивают регистр на ноль бит, оставляя его значение и все флаги неизменными — по сути NOP. Архитектура x86 технически оставляет поведение флагов при повороте на 0 неопределённым в старых редакциях SDM (CPU не изменяет OF/CF, когда счётчик равен 0), делая это безвредной, но необычной инструкцией. Мутационные движки предпочитают поворот-на-ноль потому, что он визуально напоминает реальную криптографическую или битовую операцию, заставляя аналитика тратить время на определение счётчика поворота, прежде чем обнаружить его тривиальность. Кроме того, в отличие от очевидного опкода `nop`, `rol reg, 0` кодируется в 3 байта (с байтом непосредственного операнда), предоставляя слот фиксированного размера для патчируемого мусора. При реверсинге сначала проверяйте непосредственный операнд: счётчик = 0 означает пропуск, счётчик != 0 означает настоящий поворот, требующий отслеживания.",
    },
};

const IDIOM_XCHG_EAX_NOP: Idiom = Idiom {
    en: "Single-byte 0x90 NOP — `xchg eax, eax` is the canonical encoding. Mutators don't usually use this since it's already universally recognised.",
    ru: "Однобайтный 0x90 NOP — `xchg eax, eax` это его каноническая кодировка. Мутаторы используют редко: и так известна везде.",
    tiers: super::HintTiers {
        compact_en: "xchg eax, eax — canonical 0x90 NOP",
        compact_ru: "xchg eax, eax — канонический 0x90 NOP",
        educational_en: "The 0x90 NOP opcode is architecturally defined as `xchg eax, eax` (or in x64 mode `xchg r/eax, r/eax`). Swapping EAX with itself leaves it unchanged, and on modern x86 the CPU also zeroes the upper 32 bits of RAX (as with any 32-bit register write), so even at the bit level it is a no-op. Compilers insert NOPs for instruction alignment (to place the next branch target on a 16- or 32-byte boundary for the instruction fetch unit), for function padding at the end of a code section, or as explicit `__asm nop` placeholders. Unlike the elaborate multi-byte NOP disguises favoured by obfuscators, the 0x90 NOP is immediately recognised by every disassembler and profiler as dead code, making it less attractive for obfuscation but ubiquitous in legitimate binaries for alignment purposes.",
        educational_ru: "Опкод 0x90 NOP архитектурно определён как `xchg eax, eax` (в режиме x64 — `xchg r/eax, r/eax`). Обмен EAX с самим собой оставляет его неизменным, а на современных x86 CPU также обнуляет старшие 32 бита RAX (как при любой записи в 32-битный регистр), поэтому даже на битовом уровне это no-op. Компиляторы вставляют NOP для выравнивания инструкций (чтобы следующая цель перехода оказалась на 16- или 32-байтной границе для блока выборки инструкций), для паддинга функций в конце секции кода или как явные заполнители `__asm nop`. В отличие от сложных многобайтных маскировок NOP, предпочитаемых обфускаторами, 0x90 NOP немедленно распознаётся любым дизассемблером и профилировщиком как мёртвый код, что делает его менее привлекательным для обфускации, но повсеместно встречающимся в легитимных бинарниках для целей выравнивания.",
    },
};

// ── Helpers ──────────────────────────────────────────────────────────────────

#[inline]
fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Split a typical two-operand list `"reg, reg"` / `"[mem], reg"` /
/// `"reg, imm"` into trimmed left/right halves. Returns `None` for
/// 0- or 1-operand forms.
#[inline]
fn split_two_operands(operands: &str) -> Option<(&str, &str)> {
    // Find the **first** comma at the top level — operand strings can
    // contain `[base + index*scale + disp]` which embeds no commas, so
    // a plain `split_once(',')` is sufficient.
    let (a, b) = operands.split_once(',')?;
    Some((a.trim(), b.trim()))
}

/// `true` when `operand_string` starts with the named register as a
/// whole token (case-insensitive) — `starts_with_reg("rsp, 0x20",
/// "rsp")` matches, `starts_with_reg("rspx, 0x20", "rsp")` does
/// **not** (audit M19; future register additions like AVX-mask
/// extensions would silently mis-categorise without the boundary).
#[inline]
fn starts_with_reg(operand_string: &str, reg: &str) -> bool {
    let t = operand_string.trim_start();
    if t.len() < reg.len() {
        return false;
    }
    if !t.as_bytes()[..reg.len()]
        .iter()
        .zip(reg.as_bytes())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
    {
        return false;
    }
    // Token boundary: end-of-string OR a separator that the operand
    // grammar would put after a register (`,`, whitespace, `+`, `-`,
    // `*`, `]`).
    match t.as_bytes().get(reg.len()) {
        None => true,
        Some(c) => matches!(c, b',' | b' ' | b'\t' | b'+' | b'-' | b'*' | b']'),
    }
}

/// `true` when `operand_string` lists both `dst` and `src` as the two
/// operands (case-insensitive).
#[inline]
fn contains_pair(operand_string: &str, dst: &str, src: &str) -> bool {
    if let Some((a, b)) = split_two_operands(operand_string) {
        eq(a, dst) && eq(b, src)
    } else {
        false
    }
}

/// `true` when an `lea` destination/source pair encodes
/// `lea reg, [reg+0]` — i.e. the destination matches the first
/// register inside the source bracket and there is no displacement.
///
/// Previously the prefix-strip step did
/// `trim_start_matches(is_ascii_alphabetic)` which greedily ate the
/// leading `r` of register names (`[r10+0]` became `10+0]`) and the
/// downstream comparison silently failed (audit M6). New impl finds
/// the bracket pair explicitly so the inner expression is preserved
/// intact.
fn operand_is_self_lea(dst: &str, src: &str) -> bool {
    let Some(open) = src.find('[') else {
        return false;
    };
    let Some(close) = src.rfind(']') else {
        return false;
    };
    if close <= open {
        return false;
    }
    let inside = src[open + 1..close].trim();
    let dst = dst.trim();
    // Matches "<dst>" or "<dst>+0" / "<dst> + 0".
    if eq(inside, dst) {
        return true;
    }
    // Strip a trailing "+ 0" / "+0" — left with the bare register.
    let stripped = inside
        .trim_end_matches('0')
        .trim_end()
        .trim_end_matches('+')
        .trim();
    eq(stripped, dst)
}

/// `true` when `mnemonic` is one of the conditional-jump opcodes — used
/// by the cmp/test+Jcc detector. Matches the same family the mnemonic
/// catalogue documents.
///
/// Includes the `loop` / `loope` / `loopne` / `loopz` / `loopnz`
/// family (architecturally conditional jumps on `(R/E)CX`/`ZF`) so
/// `cmp ...; loop label` patterns fire IDIOM_CMP_BRANCH — previously
/// dropped here while `boundary::is_jcc` already included them
/// (audit M1, cross-file drift).
fn is_jcc(mnemonic: &str) -> bool {
    matches!(
        mnemonic.to_ascii_lowercase().as_str(),
        "je" | "jz"
            | "jne"
            | "jnz"
            | "jl"
            | "jnge"
            | "jle"
            | "jng"
            | "jg"
            | "jnle"
            | "jge"
            | "jnl"
            | "jb"
            | "jc"
            | "jnae"
            | "jbe"
            | "jna"
            | "ja"
            | "jnbe"
            | "jae"
            | "jnc"
            | "jnb"
            | "js"
            | "jns"
            | "jo"
            | "jno"
            | "jp"
            | "jpe"
            | "jnp"
            | "jpo"
            | "jcxz"
            | "jecxz"
            | "jrcxz"
            | "loop"
            | "loope"
            | "loopne"
            | "loopz"
            | "loopnz"
    )
}

/// Recognise the integer-argument registers under x64 ABIs (Win64
/// uses RCX/RDX/R8/R9; SysV uses RDI/RSI/RDX/RCX/R8/R9). The
/// [`crate::abi`] module resolves the exact ABI-specific role; this
/// helper just flags "this is a known integer-arg register" so the
/// caller can decide whether to ask for the ABI-aware label.
fn is_x64_arg_register(reg: &str) -> bool {
    let r = reg.trim().to_ascii_lowercase();
    matches!(
        r.as_str(),
        "rcx"
            | "ecx"
            | "cx"
            | "cl"
            | "rdx"
            | "edx"
            | "dx"
            | "dl"
            | "r8"
            | "r8d"
            | "r8w"
            | "r8b"
            | "r9"
            | "r9d"
            | "r9w"
            | "r9b"
            | "rdi"
            | "edi"
            | "di"
            | "dil"
            | "rsi"
            | "esi"
            | "si"
            | "sil"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        prev: Option<(&'a str, &'a str)>,
        current: (&'a str, &'a str),
        next: Option<(&'a str, &'a str)>,
    ) -> InstructionContext<'a> {
        InstructionContext {
            prev,
            current,
            next,
        }
    }

    #[test]
    fn detects_zero_register_idiom() {
        let c = ctx(None, ("xor", "eax, eax"), None);
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("zero-out"));
        assert!(idiom.ru.contains("обнуления"));
    }

    #[test]
    fn detects_null_check() {
        let c = ctx(None, ("test", "rax, rax"), Some(("je", "0x401000")));
        let idiom = detect(&c).unwrap();
        // `test reg, reg` is more specific than the cmp/test+Jcc pair
        // recogniser, so the NULL-check description wins.
        assert!(idiom.en.contains("zero / non-zero") || idiom.en.contains("Zero / non-zero"));
    }

    #[test]
    fn detects_prologue() {
        // `push rbp` followed by `mov rbp, rsp`.
        let c = ctx(None, ("push", "rbp"), Some(("mov", "rbp, rsp")));
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("prologue"));
        assert!(idiom.ru.contains("Пролог"));
    }

    #[test]
    fn detects_epilogue_leave_ret() {
        let c = ctx(None, ("leave", ""), Some(("ret", "")));
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("epilogue"));
    }

    #[test]
    fn detects_epilogue_pop_ret() {
        let c = ctx(None, ("pop", "rbp"), Some(("ret", "")));
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("epilogue"));
    }

    #[test]
    fn detects_stack_alloc_and_free() {
        let alloc = detect(&ctx(None, ("sub", "rsp, 0x20"), None)).unwrap();
        assert!(alloc.en.contains("Stack"));

        let free = detect(&ctx(None, ("add", "rsp, 0x20"), None)).unwrap();
        assert!(free.en.contains("Stack"));
    }

    #[test]
    fn detects_cmp_branch() {
        let c = ctx(None, ("cmp", "eax, 1"), Some(("je", "0x401000")));
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("Comparison"));
    }

    #[test]
    fn detects_get_ip_idiom() {
        let c = ctx(None, ("call", "$+5"), Some(("pop", "ebx")));
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("Get-IP"));
    }

    #[test]
    fn detects_rdtsc_timing_pair() {
        let c = ctx(Some(("rdtsc", "")), ("rdtsc", ""), None);
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("timing"));
    }

    #[test]
    fn detects_int3_bp() {
        let c = ctx(None, ("int", "3"), None);
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("breakpoint"));
    }

    #[test]
    fn detects_nop_filler_lea_self() {
        let c = ctx(None, ("lea", "rax, [rax+0]"), None);
        let idiom = detect(&c).unwrap();
        assert!(idiom.en.contains("NOP"));
    }

    #[test]
    fn no_match_for_plain_instruction() {
        // A `mov rax, rbx` between unrelated instructions is plain
        // data movement — no idiom.
        let c = ctx(
            Some(("mov", "rcx, rdx")),
            ("mov", "rax, rbx"),
            Some(("add", "rax, 1")),
        );
        assert!(detect(&c).is_none());
    }

    #[test]
    fn descriptions_are_terse() {
        let c = ctx(None, ("xor", "eax, eax"), None);
        let i = detect(&c).unwrap();
        assert!(i.en.chars().count() <= 240, "EN idiom too long");
        assert!(i.ru.chars().count() <= 240, "RU idiom too long");
    }
}
