//! Function / basic-block boundary recogniser.
//!
//! Reverse engineers spend a lot of time asking "is this the start of
//! a function?", "is this the end?", "where does this basic block
//! end?". The decompilers we don't have answer these questions with
//! full CFG analysis; this module answers them with cheap local
//! pattern-matching on the same prev / current / next triple the
//! [`super::idiom`] / [`super::compiler`] / [`super::antidisasm`]
//! detectors consume.
//!
//! The result is "best-effort, pure, single-line label" — fine for an
//! educational tooltip that nudges newcomers toward the right
//! interpretation. It is **not** a substitute for a real CFG / call-
//! graph; it cannot tell that `call __noreturn` ends a function or
//! that `jmp` into the middle of an instruction kicks off a new
//! block.
//!
//! Pairs with:
//! * [`super::idiom`] — already detects the classic 32/64 prologue
//!   `push rbp; mov rbp, rsp` as a single idiom; this module folds
//!   that into a richer "Function start" boundary and adds the
//!   matching epilogue / block-terminator labels.
//! * [`super::compiler`] — detects the Win64 leaf-frame opening
//!   (`sub rsp, N` without `push rbp`); this module promotes that to
//!   a "Function start (leaf)" boundary when the recognisers agree.

use crate::i18n::Locale;

/// One detected boundary. Locale-aware text via
/// [`Boundary::description`] (Standard tier) or
/// [`Boundary::description_for`] (verbosity-aware with Compact /
/// Educational fallback).
#[derive(Debug, Clone, Copy)]
pub struct Boundary {
    /// English Standard-tier description.
    pub en: &'static str,
    /// Russian Standard-tier description.
    pub ru: &'static str,
    /// Compact / Educational tier strings — empty by default; the
    /// renderer falls back to `en`/`ru` when a tier hasn't been
    /// authored.
    pub tiers: super::HintTiers,
}

impl Boundary {
    /// Locale-appropriate Standard-tier description. Kept stable
    /// for downstream callers that haven't adopted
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
        super::hint_verbosity::pick(&self.tiers, self.en, self.ru, locale, verbosity)
    }
}

/// Same shape as the other detectors in this module but kept separate
/// so each detector's API can evolve independently.
pub struct BoundaryContext<'a> {
    /// Previous instruction `(mnemonic, operands)`.
    pub prev: Option<(&'a str, &'a str)>,
    /// Current instruction.
    pub current: (&'a str, &'a str),
    /// Next instruction.
    pub next: Option<(&'a str, &'a str)>,
}

/// Run every boundary recogniser. Returns the first match —
/// recognisers are ordered by specificity so the most informative
/// label wins (e.g. "Function epilogue (leave; ret)" beats the bare
/// "Block terminator (ret)").
#[must_use]
pub fn detect(ctx: &BoundaryContext<'_>) -> Option<Boundary> {
    let (mn, op) = ctx.current;

    // ── 1. Function epilogue ─────────────────────────────────────────────
    //
    // `leave; ret` is the canonical x86 epilogue — `leave` reverses
    // `enter`/`push rbp; mov rbp, rsp; sub rsp, N` and `ret` returns.
    if eq(mn, "leave")
        && let Some((next_m, _)) = ctx.next
        && (eq(next_m, "ret") || eq(next_m, "retn") || eq(next_m, "retf"))
    {
        return Some(BOUNDARY_EPILOGUE_LEAVE_RET);
    }
    // `pop rbp; ret` — manual leave (no `leave` opcode) — common in
    // hand-written or non-MSVC code.
    if (eq(mn, "ret") || eq(mn, "retn") || eq(mn, "retf"))
        && let Some((prev_m, prev_op)) = ctx.prev
        && eq(prev_m, "pop")
        && (eq(prev_op.trim(), "rbp") || eq(prev_op.trim(), "ebp"))
    {
        return Some(BOUNDARY_EPILOGUE_POP_RET);
    }
    // `add rsp, N; ret` — Win64 leaf epilogue (no frame pointer to
    // restore).
    if (eq(mn, "ret") || eq(mn, "retn") || eq(mn, "retf"))
        && let Some((prev_m, prev_op)) = ctx.prev
        && eq(prev_m, "add")
        && prev_op
            .split_once(',')
            .is_some_and(|(a, _)| eq(a.trim(), "rsp") || eq(a.trim(), "esp"))
    {
        return Some(BOUNDARY_EPILOGUE_LEAF_RET);
    }
    // Bare `ret` / `iret` / `sysret` — function end (block terminator
    // gets a more specific label below if neighbours match).
    //
    // Anti-double-fire (audit H5): when this `ret` directly follows
    // a `leave`, the previous row already painted "Function epilogue
    // (`leave; ret`)" via the more-specific arm above — anchored on
    // the `leave` step. We must NOT also paint the generic "Function
    // return" on the matching `ret`, otherwise every framed epilogue
    // produces two boundary tooltips on adjacent rows.
    let prev_was_recognised_epilogue_step = ctx.prev.is_some_and(|(pm, _)| eq(pm, "leave"));
    if !prev_was_recognised_epilogue_step
        && (eq(mn, "ret")
            || eq(mn, "retn")
            || eq(mn, "retf")
            || eq(mn, "iret")
            || eq(mn, "iretd")
            || eq(mn, "iretq")
            || eq(mn, "sysret")
            || eq(mn, "sysexit"))
    {
        return Some(BOUNDARY_FUNCTION_END);
    }

    // ── 2. Function prologue ─────────────────────────────────────────────
    //
    // `push rbp; mov rbp, rsp` (or 32-bit `push ebp; mov ebp, esp`)
    // — the classical frame-pointer setup. The current instruction
    // is the `push`; the next is the `mov`. We anchor on the `push`
    // step so the boundary sits on the entry point row.
    if eq(mn, "push")
        && (eq(op.trim(), "rbp") || eq(op.trim(), "ebp"))
        && let Some((nm, no)) = ctx.next
        && eq(nm, "mov")
        && contains_pair(no, "rbp", "rsp")
    {
        return Some(BOUNDARY_FUNCTION_START_FRAMED);
    }
    // Sometimes the prologue is split with an `endbr64` / `endbr32`
    // (CET shadow-stack landing pad) before the `push rbp`. Match
    // the landing pad as a function start in its own right — the
    // CFI-instrumented entry is a high-confidence anchor.
    if eq(mn, "endbr64") || eq(mn, "endbr32") {
        return Some(BOUNDARY_FUNCTION_START_CET);
    }

    // ── 3. Block-level terminators (other than `ret`, handled above) ─────
    //
    // Unconditional jump ends a block — the next instruction (if
    // reachable at all) is the start of a new block. The previous
    // `jmpf`/`jmpq` arms were AT&T-syntax (size-suffixed) variants
    // that the rest of this catalogue doesn't catalogue — dropping
    // them avoids straddling Intel/AT&T syntax (audit M5).
    if eq(mn, "jmp") {
        return Some(BOUNDARY_BLOCK_END_JMP);
    }
    // Conditional jumps fork a block: the fall-through path *and*
    // the taken path each start a new block.
    if is_jcc(mn) {
        return Some(BOUNDARY_BLOCK_FORK_JCC);
    }

    None
}

// ── Catalogue ────────────────────────────────────────────────────────────────

const BOUNDARY_FUNCTION_START_FRAMED: Boundary = Boundary {
    en: "Function start (framed prologue): `push rbp; mov rbp, rsp` sets up a frame pointer — the entry point of a non-leaf function.",
    ru: "Начало функции (framed prologue): `push rbp; mov rbp, rsp` устанавливает frame-указатель — точка входа non-leaf функции.",
    tiers: super::HintTiers {
        compact_en: "Framed prologue: `push rbp; mov rbp, rsp`",
        compact_ru: "Framed пролог: `push rbp; mov rbp, rsp`",
        educational_en: "The sequence `push rbp; mov rbp, rsp` is the standard System V AMD64 ABI and MSVC x64 frame-pointer prologue, establishing `rbp` as a stable base for frame-relative addressing (`[rbp-8]`, `[rbp+16]`, etc.). The compiler emits it for non-leaf functions — those that call other functions and therefore need a reliable stack frame across the callee's own prologue/epilogue. In the source, this boundary marks the opening brace of any function complex enough to require a frame pointer (no-omit-frame-pointer builds always emit it; release builds may omit it and use `rsp`-relative addressing instead). Debuggers and unwinders walk the frame-pointer chain (`rbp -> saved rbp -> ...`) to reconstruct a call stack; spotting this pattern tells you you're at a function entry that cooperates with that chain. In a stripped binary the address of this instruction is often the only reliable function-start anchor available without a symbol table.",
        educational_ru: "Последовательность `push rbp; mov rbp, rsp` — стандартный пролог для System V AMD64 ABI и MSVC x64, устанавливающий `rbp` как стабильную базу для frame-relative адресации (`[rbp-8]`, `[rbp+16]` и т.д.). Компилятор генерирует его для non-leaf функций — тех, что вызывают другие функции и потому нуждаются в надёжном фрейме поверх пролога/эпилога вызываемой. На уровне исходного кода эта граница соответствует открывающей скобке функции, достаточно сложной, чтобы требовать frame-pointer (сборки с no-omit-frame-pointer всегда его эмитируют; release-сборки могут опускать его, используя `rsp`-relative адресацию). Отладчики и unwinder'ы обходят цепочку frame-pointer'ов (`rbp -> сохранённый rbp -> ...`), чтобы восстановить call stack; обнаружив этот паттерн, вы находитесь у входа функции, кооперирующей с этой цепочкой. В stripped-бинарнике адрес этой инструкции зачастую является единственным надёжным якорем начала функции без таблицы символов.",
    },
};

const BOUNDARY_FUNCTION_START_CET: Boundary = Boundary {
    en: "Function start (CET landing pad): `endbr64`/`endbr32` is the Intel CET shadow-stack landing pad — the indirect-branch target marker placed at the top of every function compiled with CET.",
    ru: "Начало функции (CET landing pad): `endbr64`/`endbr32` — Intel CET landing pad для shadow-stack — маркер цели indirect-branch в начале каждой функции, скомпилированной с CET.",
    tiers: super::HintTiers {
        compact_en: "CET landing pad: `endbr64`/`endbr32` function entry",
        compact_ru: "CET landing pad: `endbr64`/`endbr32` вход функции",
        educational_en: "Intel Control-flow Enforcement Technology (CET), introduced in Tiger Lake (2020) and codified in the Intel SDM Vol. 1 Ch. 18, adds two orthogonal mitigations: Shadow Stack (tracks return addresses separately from `rsp`) and Indirect Branch Tracking (IBT). `endbr64` (`F3 0F 1E FA`) is the IBT landing-pad opcode: every valid indirect-call or indirect-jump target must begin with it, or the CPU raises a `#CP` fault. A function compiled with `-fcf-protection=branch` (GCC/Clang) or `/guard:cf` (MSVC) starts with `endbr64` so that indirect calls through a function pointer are allowed; direct calls skip the landing-pad check entirely. In a reverse-engineering context, scanning for `F3 0F 1E FA` bytes is a reliable, symbol-independent way to enumerate function entry points in CET-hardened binaries (kernel modules, recent system libraries). The instruction is a NOP on CPUs without CET support, so it carries zero performance penalty on older hardware.",
        educational_ru: "Intel Control-flow Enforcement Technology (CET), появившийся в Tiger Lake (2020) и описанный в Intel SDM Vol. 1 Гл. 18, добавляет две ортогональные защиты: Shadow Stack (ведёт отдельный стек адресов возврата) и Indirect Branch Tracking (IBT). `endbr64` (`F3 0F 1E FA`) — опкод IBT landing-pad: каждая допустимая цель косвенного вызова или перехода обязана начинаться с него, иначе процессор генерирует `#CP`. Функция, скомпилированная с `-fcf-protection=branch` (GCC/Clang) или `/guard:cf` (MSVC), начинается с `endbr64`, чтобы косвенные вызовы через указатель на функцию были разрешены; прямые вызовы landing-pad-проверку пропускают. При реверсинге поиск байт `F3 0F 1E FA` — надёжный, независимый от символов способ перечислить точки входа функций в CET-защищённых бинарниках (модули ядра, новые системные библиотеки). На процессорах без поддержки CET инструкция — обычный NOP, штраф производительности на старом железе нулевой.",
    },
};

const BOUNDARY_EPILOGUE_LEAVE_RET: Boundary = Boundary {
    en: "Function epilogue (`leave; ret`): the canonical x86 exit sequence — `leave` undoes `enter` (or its `push rbp; mov rbp, rsp; sub rsp, N` expansion), `ret` returns.",
    ru: "Эпилог функции (`leave; ret`): канонический выход x86 — `leave` отменяет `enter` (или его раскрытие `push rbp; mov rbp, rsp; sub rsp, N`), `ret` возвращает управление.",
    tiers: super::HintTiers {
        compact_en: "`leave; ret` framed epilogue",
        compact_ru: "Framed эпилог `leave; ret`",
        educational_en: "`leave` is a single-byte opcode (`C9`) that restores the frame pointer and stack pointer simultaneously: it executes `mov rsp, rbp; pop rbp`, which is the exact inverse of `push rbp; mov rbp, rsp` from the prologue. The immediately following `ret` pops the saved return address from `rsp` and transfers control. Together this two-instruction sequence closes the source-level function scope opened by the matching framed prologue. GCC and Clang on Linux tend to emit `leave; ret` even in optimised builds when a frame pointer is present; MSVC often expands to `mov rsp, rbp; pop rbp; ret` explicitly. In stripped binaries, finding `C9 C3` (or `C9 CB` for `retf`) is an O(n) heuristic for locating function tails without walking a call graph.",
        educational_ru: "`leave` — однобайтовый опкод (`C9`), одновременно восстанавливающий frame-pointer и stack-pointer: он выполняет `mov rsp, rbp; pop rbp` — точное обращение пролога `push rbp; mov rbp, rsp`. Следующий за ним `ret` извлекает сохранённый адрес возврата из `rsp` и передаёт управление. Вместе эти две инструкции закрывают область видимости функции, открытую соответствующим framed-прологом. GCC и Clang на Linux склонны генерировать `leave; ret` даже в оптимизированных сборках при наличии frame-pointer; MSVC часто разворачивает явно: `mov rsp, rbp; pop rbp; ret`. В stripped-бинарнике поиск `C9 C3` (или `C9 CB` для `retf`) — O(n)-эвристика для обнаружения концов функций без обхода call-графа.",
    },
};

const BOUNDARY_EPILOGUE_POP_RET: Boundary = Boundary {
    en: "Function epilogue (`pop rbp; ret`): manual frame teardown without the `leave` opcode — common in hand-written assembly or non-MSVC compilers.",
    ru: "Эпилог функции (`pop rbp; ret`): ручная разборка фрейма без `leave` — типично для рукописного асма или non-MSVC компиляторов.",
    tiers: super::HintTiers {
        compact_en: "`pop rbp; ret` manual frame teardown",
        compact_ru: "Ручная разборка фрейма `pop rbp; ret`",
        educational_en: "Instead of using the `leave` shorthand, this epilogue manually restores the saved frame pointer with `pop rbp`, then returns with `ret`. Functionally identical to `leave; ret`, it is preferred by some compiler back-ends and hand-written assembly authors who want to make each operation explicit. NASM programmers and older MASM code commonly use this form; you will also see it in obfuscated or mutation-engine output where `leave` (`C9`) is swapped for the two-byte `pop rbp` to avoid a recognisable single-byte epilogue marker. In a CFG reconstruction, `pop rbp; ret` carries the same semantics as `leave; ret`: the function returns, the caller owns the next instruction, and everything between the matching prologue `push rbp` and this `pop rbp` constitutes the function body.",
        educational_ru: "Вместо сокращения `leave` этот эпилог явно восстанавливает сохранённый frame-pointer инструкцией `pop rbp`, затем возвращает управление через `ret`. Функционально идентично `leave; ret`; предпочтительно для некоторых компиляторных бэкэндов и авторов рукописного ассемблера, желающих сделать каждую операцию явной. Программисты на NASM и старый код MASM часто используют именно эту форму; она встречается и в обфусцированном или mutation-engine-выводе, где `leave` (`C9`) заменяется двухбайтным `pop rbp`, чтобы избежать узнаваемого однобайтового маркера эпилога. При реконструкции CFG `pop rbp; ret` несёт ту же семантику, что и `leave; ret`: функция возвращается, вызывающий владеет следующей инструкцией, а всё между соответствующим `push rbp` из пролога и этим `pop rbp` составляет тело функции.",
    },
};

const BOUNDARY_EPILOGUE_LEAF_RET: Boundary = Boundary {
    en: "Leaf-function epilogue (`add rsp, N; ret`): the function uses no frame pointer — the closing `add rsp, N` reverses the matching `sub rsp, N` from the prologue.",
    ru: "Эпилог leaf-функции (`add rsp, N; ret`): функция не использует frame-указатель — закрывающее `add rsp, N` отменяет соответствующее `sub rsp, N` из пролога.",
    tiers: super::HintTiers {
        compact_en: "Leaf epilogue: `add rsp, N; ret`",
        compact_ru: "Leaf-эпилог: `add rsp, N; ret`",
        educational_en: "A leaf function (one that calls no other functions) does not need a frame pointer; it allocates local stack space with `sub rsp, N` at entry and reclaims it with `add rsp, N` at exit. The Win64 ABI (and Linux with `-fomit-frame-pointer`) favours this pattern because it saves the two instructions for `push rbp; mov rbp, rsp` and the matching teardown, reducing function call overhead. The value `N` is always 8-aligned (Win64 requires 16-byte alignment at the `call` site, so `N` is chosen to keep `rsp` aligned after the implicit 8-byte `ret` address push). In reverse engineering, the asymmetry between the `sub` at the top and the `add` at the bottom is a reliable span to bracket the function body when no frame pointer chain exists. Stripping away shadow-space padding (`N = 0x28` = 5 slots of 8 bytes each) is a common first step when reconstructing Win64 leaf-function locals.",
        educational_ru: "Leaf-функция (не вызывающая других функций) не нуждается в frame-pointer; она выделяет место для локальных переменных через `sub rsp, N` при входе и освобождает через `add rsp, N` при выходе. Win64 ABI (и Linux с `-fomit-frame-pointer`) предпочитают этот паттерн, поскольку он экономит две инструкции `push rbp; mov rbp, rsp` и соответствующий демонтаж, снижая накладные расходы вызова. Значение `N` всегда выровнено по 8 (Win64 требует выравнивания по 16 байт в точке `call`, поэтому `N` выбирается так, чтобы `rsp` оставался выровненным после неявного 8-байтного push адреса возврата). При реверсинге асимметрия между `sub` в начале и `add` в конце — надёжный способ установить границы тела функции при отсутствии цепочки frame-pointer. Типичный первый шаг при реконструкции локальных переменных leaf-функции Win64 — отбросить shadow-space padding (`N = 0x28` = 5 слотов по 8 байт).",
    },
};

const BOUNDARY_FUNCTION_END: Boundary = Boundary {
    en: "Function return (`ret` / `iret` / `sysret`): hands control back to the caller — the next bytes are usually the start of another function (or alignment padding).",
    ru: "Возврат из функции (`ret` / `iret` / `sysret`): возвращает управление вызывающему — далее обычно следует начало другой функции (или выравнивающий паддинг).",
    tiers: super::HintTiers {
        compact_en: "`ret`/`iret`/`sysret` — function end",
        compact_ru: "`ret`/`iret`/`sysret` — конец функции",
        educational_en: "A bare `ret` pops the top-of-stack return address into `rip` and resumes execution at the call site; `iret`/`iretq` additionally pops `cs`, `rflags`, `rsp`, and `ss` (used to return from interrupt or exception handlers); `sysret` returns from a kernel SYSCALL handler back to ring-3 user code. In a linear disassembly listing, the bytes immediately following a `ret`-family instruction are either the entry of the next function, inter-function alignment NOPs (`0x90`) or `INT3` breakpoints (`0xCC`) inserted by the linker, or dead bytes (e.g. the unused half of a padding block). Recognising that the current instruction is a function terminator helps the analyst know to start a new function context on the very next non-padding instruction rather than incorrectly treating it as a continuation of the current function.",
        educational_ru: "Голый `ret` извлекает адрес возврата из вершины стека в `rip` и продолжает выполнение в точке вызова; `iret`/`iretq` дополнительно извлекает `cs`, `rflags`, `rsp` и `ss` (используется для возврата из обработчиков прерываний/исключений); `sysret` возвращает из SYSCALL-обработчика ядра обратно в ring-3. В линейном листинге дизассемблера байты сразу после инструкции семейства `ret` — либо начало следующей функции, либо выравнивающие NOP (`0x90`) / `INT3` (`0xCC`), вставленные компоновщиком, либо мёртвые байты (например, неиспользуемая часть блока padding). Распознавание текущей инструкции как терминатора функции помогает аналитику начать новый функциональный контекст с ближайшей значимой инструкции, а не ошибочно трактовать её как продолжение текущей функции.",
    },
};

const BOUNDARY_BLOCK_END_JMP: Boundary = Boundary {
    en: "Block terminator (unconditional `jmp`): control transfers unconditionally — the next byte starts a new basic block (only reachable via separate flow).",
    ru: "Конец блока (безусловный `jmp`): управление передаётся безусловно — следующий байт начинает новый basic block (доступный только через другой поток).",
    tiers: super::HintTiers {
        compact_en: "Unconditional `jmp` — block end",
        compact_ru: "Безусловный `jmp` — конец блока",
        educational_en: "A basic block in compiler theory is a maximal straight-line sequence of instructions with exactly one entry and one exit; an unconditional `jmp` is the exit of the current block and implicitly defines the start of the next. The instruction at `jmp`'s target is a block entry, and the byte immediately after the `jmp` opcode begins another block that is only reachable if some other flow (an earlier `je`, another `jmp`, or a `call`) targets it. In optimised code, tail-call elimination replaces a `call; ret` pair with a bare `jmp` to the callee, so the target may be the entry of a different function rather than another block in the same function. Anti-disasm tools exploit this: placing garbage bytes between a `jmp` and its target causes linear-sweep disassemblers to decode those bytes as phantom instructions; recursive-descent / CFG-based disassemblers skip them correctly.",
        educational_ru: "Базовый блок в теории компиляторов — максимальная прямолинейная последовательность инструкций ровно с одним входом и одним выходом; безусловный `jmp` является выходом текущего блока и неявно определяет начало следующего. Инструкция по цели `jmp` — вход нового блока, а байт сразу после опкода `jmp` начинает другой блок, достижимый только через иной поток (более ранний `je`, другой `jmp` или `call`). В оптимизированном коде tail-call elimination заменяет пару `call; ret` голым `jmp` к вызываемому, так что целью может быть вход другой функции, а не очередной блок той же. Антидизассемблерные инструменты эксплуатируют это: мусорные байты между `jmp` и его целью заставляют линейный sweep-дизассемблер декодировать их как фантомные инструкции; дизассемблеры на основе рекурсивного спуска / CFG пропускают их корректно.",
    },
};

const BOUNDARY_BLOCK_FORK_JCC: Boundary = Boundary {
    en: "Block fork (conditional jump): the fall-through and the taken path each start a new basic block.",
    ru: "Развилка блока (условный переход): путь fall-through и путь taken — каждый начинает новый basic block.",
    tiers: super::HintTiers {
        compact_en: "Jcc — block fork (fall-through + taken)",
        compact_ru: "Jcc — развилка (fall-through + taken)",
        educational_en: "A conditional jump (Jcc — any of `je`, `jne`, `jl`, `jge`, `ja`, `jb`, `js`, `jo`, `jrcxz`, `loop`, etc.) ends the current basic block and produces two successor edges in the CFG: the fall-through edge (condition not taken, execution continues at the next sequential instruction) and the taken edge (condition satisfied, execution jumps to the target). Compilers lay these edges out to minimise branch mis-prediction: the more likely path is usually the fall-through, and the taken path is the rare exception or loop back-edge. When you see a Jcc, the two successor addresses are equally important for continued analysis — following only the fall-through misses entire code paths. In obfuscated binaries, Jccs with opaque predicates (rigged condition that is always true or always false) act as unconditional jumps; the dead path contains garbage or junk instructions that inflate the apparent function size.",
        educational_ru: "Условный переход (Jcc — любой из `je`, `jne`, `jl`, `jge`, `ja`, `jb`, `js`, `jo`, `jrcxz`, `loop` и т.д.) завершает текущий базовый блок и добавляет два ребра-преемника в CFG: ребро fall-through (условие не выполнено, выполнение продолжается со следующей инструкции) и ребро taken (условие выполнено, переход к цели). Компиляторы размещают эти рёбра так, чтобы минимизировать неправильные предсказания ветвей: более вероятный путь обычно является fall-through, а taken — редкое исключение или обратное ребро цикла. Встретив Jcc, нужно отслеживать оба адреса-преемника — следование только по fall-through упускает целые ветви кода. В обфусцированных бинарниках Jcc с опaque-предикатами (намеренно заданное условие, всегда истинное или ложное) действуют как безусловные переходы; мёртвая ветвь содержит мусор или балластные инструкции, раздувающие видимый размер функции.",
    },
};

// ── Helpers ──────────────────────────────────────────────────────────────────

#[inline]
fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// Test whether the operand text is `<dst>, <src>` for the given
/// register pair (case-insensitive, trim-tolerant).
fn contains_pair(op: &str, dst: &str, src: &str) -> bool {
    let Some((a, b)) = op.split_once(',') else {
        return false;
    };
    eq(a.trim(), dst) && eq(b.trim(), src)
}

/// Is `mn` one of the conditional-jump mnemonics? Covers the full
/// short / near Jcc family the disassemblers in common use emit.
fn is_jcc(mn: &str) -> bool {
    matches!(
        mn.to_ascii_lowercase().as_str(),
        "ja" | "jae"
            | "jb"
            | "jbe"
            | "jc"
            | "je"
            | "jg"
            | "jge"
            | "jl"
            | "jle"
            | "jna"
            | "jnae"
            | "jnb"
            | "jnbe"
            | "jnc"
            | "jne"
            | "jng"
            | "jnge"
            | "jnl"
            | "jnle"
            | "jno"
            | "jnp"
            | "jns"
            | "jnz"
            | "jo"
            | "jp"
            | "jpe"
            | "jpo"
            | "js"
            | "jz"
            | "jcxz"
            | "jecxz"
            | "jrcxz"
            | "loop"
            | "loope"
            | "loopne"
            | "loopz"
            | "loopnz",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        prev: Option<(&'a str, &'a str)>,
        cur: (&'a str, &'a str),
        next: Option<(&'a str, &'a str)>,
    ) -> BoundaryContext<'a> {
        BoundaryContext {
            prev,
            current: cur,
            next,
        }
    }

    #[test]
    fn detects_framed_prologue() {
        let b = detect(&ctx(None, ("push", "rbp"), Some(("mov", "rbp, rsp")))).unwrap();
        assert!(b.en.contains("Function start"));
    }

    #[test]
    fn detects_cet_landing_pad() {
        let b = detect(&ctx(None, ("endbr64", ""), None)).unwrap();
        assert!(b.en.contains("CET"));
    }

    #[test]
    fn detects_leave_ret() {
        let b = detect(&ctx(None, ("leave", ""), Some(("ret", "")))).unwrap();
        assert!(b.en.contains("leave; ret"));
    }

    #[test]
    fn detects_pop_ret() {
        let b = detect(&ctx(Some(("pop", "rbp")), ("ret", ""), None)).unwrap();
        assert!(b.en.contains("pop rbp; ret"));
    }

    #[test]
    fn detects_leaf_ret() {
        let b = detect(&ctx(Some(("add", "rsp, 0x28")), ("ret", ""), None)).unwrap();
        assert!(b.en.contains("Leaf-function"));
    }

    #[test]
    fn detects_bare_ret_as_function_end() {
        // Without a recognisable predecessor, a `ret` is still
        // labelled as a function return (just not the more specific
        // epilogue patterns).
        let b = detect(&ctx(None, ("ret", ""), None)).unwrap();
        assert!(b.en.contains("Function return"));
    }

    #[test]
    fn detects_unconditional_jmp_as_block_end() {
        let b = detect(&ctx(None, ("jmp", "0x401234"), None)).unwrap();
        assert!(b.en.contains("Block terminator"));
    }

    #[test]
    fn detects_jcc_as_block_fork() {
        let b = detect(&ctx(None, ("je", "0x401234"), None)).unwrap();
        assert!(b.en.contains("Block fork"));
    }

    #[test]
    fn no_match_for_plain_mov() {
        assert!(detect(&ctx(None, ("mov", "rax, rbx"), None)).is_none());
    }

    #[test]
    fn no_match_for_arithmetic() {
        assert!(detect(&ctx(None, ("add", "rax, 1"), None)).is_none());
    }

    #[test]
    fn loop_recognised_as_block_fork() {
        // `loop` is a conditional jump (`ecx != 0`).
        let b = detect(&ctx(None, ("loop", "0x401234"), None)).unwrap();
        assert!(b.en.contains("Block fork"));
    }

    #[test]
    fn ret_after_leave_does_not_double_fire_as_function_end() {
        // Regression for audit H5: the `leave; ret` epilogue is
        // anchored on the `leave` row and labelled
        // BOUNDARY_EPILOGUE_LEAVE_RET. The immediately-following
        // `ret` row used to **also** match the generic
        // BOUNDARY_FUNCTION_END arm, producing two boundary
        // tooltips on adjacent rows. Now suppressed.
        let b = detect(&ctx(Some(("leave", "")), ("ret", ""), None));
        assert!(b.is_none(), "ret after leave must not fire a second time");
    }
}
