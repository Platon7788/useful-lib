//! Compiler-emit pattern recogniser.
//!
//! Modern compilers (MSVC, Clang, GCC, ICC) lay down stereotyped
//! instruction sequences for things the language doesn't have a
//! single opcode for: process / thread environment access, large
//! stack allocation with `__chkstk`, vtable indirect calls, SEH
//! frame setup, leaf-function recognition, etc. Recognising these
//! sequences turns "hex soup" into "ah, that's a virtual method
//! call".
//!
//! Each recogniser is **pure** and side-effect-free; they take the
//! same `prev / current / next` triple the [`super::idiom`] detector
//! consumes (plus the chosen [`super::abi::Abi`]) and return one
//! [`CompilerPattern`] when a match fires.
//!
//! Pairs with [`super::idiom`] (multi-instruction patterns generic
//! across compilers) and [`super::operand`] (TIB / PEB recognition
//! for the segment-based ones).

use crate::i18n::Locale;

use super::abi::{Abi, is_canonical_x86_register};

/// One recognised compiler pattern. Locale-aware text via
/// [`CompilerPattern::description`] (Standard tier) or
/// [`CompilerPattern::description_for`] (verbosity-aware with
/// Compact / Educational fallback).
#[derive(Debug, Clone, Copy)]
pub struct CompilerPattern {
    /// English Standard-tier description.
    pub en: &'static str,
    /// Russian Standard-tier description.
    pub ru: &'static str,
    /// Compact / Educational tier strings — empty by default; the
    /// renderer falls back to `en`/`ru` when a tier hasn't been
    /// authored.
    pub tiers: super::HintTiers,
}

impl CompilerPattern {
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

/// Same shape as `idiom::InstructionContext` but kept separate so
/// each module's API can evolve independently. (We could share a
/// type later — for now the duplication is cheap and avoids
/// cross-module coupling.)
pub struct CompilerContext<'a> {
    /// Previous instruction `(mnemonic, operands)`.
    pub prev: Option<(&'a str, &'a str)>,
    /// Current instruction.
    pub current: (&'a str, &'a str),
    /// Next instruction.
    pub next: Option<(&'a str, &'a str)>,
    /// Active calling convention — drives Win64-vs-SysV-specific
    /// recognisers (PEB-via-GS vs PEB-via-FS, shadow-space sub
    /// patterns, etc.).
    pub abi: Abi,
}

/// Run every recogniser. Returns the first match — recognisers are
/// ordered by specificity (most specific first).
#[must_use]
pub fn detect(ctx: &CompilerContext<'_>) -> Option<CompilerPattern> {
    let (mn, op) = ctx.current;
    // Normalise operand once for case-insensitive substring checks.
    // The previous code did raw `op.contains("gs:[0x60]")` which
    // missed `GS:[0x60]` from uppercase-syntax emitters (MASM, IDA
    // theme variants, Capstone `MASM_SYNTAX`, audit H6 / H8).
    let lop = op.to_ascii_lowercase();
    let cmp = |needle: &str| lop.contains(needle);

    // ── 1. PEB / TEB / TIB access via segment registers ──────────────────
    //
    // `mov reg, gs:[0x60]` — Win64 PEB pointer. The most reliable
    // anchor for finding loaded modules without a `LoadLibrary`.
    if eq(mn, "mov") && (cmp("gs:[0x60]") || cmp("gs:[60h]") || cmp("gs:[96]")) {
        return Some(PATTERN_PEB_WIN64);
    }
    // `mov reg, fs:[0x30]` — Win32 PEB pointer (or Win64 WoW64 path).
    if eq(mn, "mov") && (cmp("fs:[0x30]") || cmp("fs:[30h]") || cmp("fs:[48]")) {
        return Some(PATTERN_PEB_WIN32);
    }
    // `mov reg, gs:[0x30]` — Win64 TEB self-pointer.
    if eq(mn, "mov") && (cmp("gs:[0x30]") || cmp("gs:[30h]") || cmp("gs:[48]")) {
        return Some(PATTERN_TEB_SELF_WIN64);
    }
    // `mov reg, fs:[0x18]` — Win32 TIB self-pointer.
    if eq(mn, "mov") && (cmp("fs:[0x18]") || cmp("fs:[18h]") || cmp("fs:[24]")) {
        return Some(PATTERN_TIB_SELF_WIN32);
    }
    // `mov fs:[0], esp` — Win32 SEH frame install (closing step of
    // a `try`/`__try` setup). Must run before the generic
    // `fs:[0]` chain-access matcher so the stricter pattern wins.
    //
    // The bracket-head sniff accepts BOTH `fs:[0]` and `fs:[0x0]`
    // forms so the install / uninstall arms stay in sync with the
    // generic chain-access arm below (audit M12).
    let lhs_is_seh_head = |lhs: &str| {
        let l = lhs.to_ascii_lowercase();
        l.contains("fs:[0]") || l.contains("fs:[0x0]")
    };
    if eq(mn, "mov")
        && (contains_after_size_prefix(&lop, "fs:[0]")
            || contains_after_size_prefix(&lop, "fs:[0x0]"))
        && op
            .split_once(',')
            .is_some_and(|(lhs, rhs)| lhs_is_seh_head(lhs) && eq(rhs.trim(), "esp"))
    {
        return Some(PATTERN_SEH_INSTALL_WIN32);
    }
    // `mov fs:[0], <something other than esp>` — Win32 SEH frame
    // removal (handler chain restored on scope exit).
    if eq(mn, "mov")
        && (contains_after_size_prefix(&lop, "fs:[0]")
            || contains_after_size_prefix(&lop, "fs:[0x0]"))
        && op
            .split_once(',')
            .is_some_and(|(lhs, rhs)| lhs_is_seh_head(lhs) && !eq(rhs.trim(), "esp"))
    {
        return Some(PATTERN_SEH_UNINSTALL_WIN32);
    }
    // `mov reg, fs:[0]` — Win32 SEH chain head read.
    if eq(mn, "mov") && (cmp("fs:[0]") || cmp("fs:[0x0]")) {
        return Some(PATTERN_SEH_CHAIN_WIN32);
    }

    // ── 2. Stack probe via __chkstk ──────────────────────────────────────
    //
    // Compilers emit a `call __chkstk` (or `call _alloca_probe` on
    // older MSVC) when a function allocates more than one page on
    // the stack. The probe walks the new range to make sure the
    // stack guard page gets a touch.
    if eq(mn, "call")
        && (op.contains("__chkstk")
            || op.contains("_chkstk")
            || op.contains("_alloca_probe")
            || op.contains("_alloca"))
    {
        return Some(PATTERN_CHKSTK);
    }

    // ── 3. Win64 leaf function — `sub rsp, N`/`add rsp, N` w/o `push rbp` ─
    //
    // Detect the `sub rsp, N` opening of a leaf function (no frame
    // pointer). The trigger is `sub rsp, N` at the very start of a
    // function — i.e. `prev` is either `None` (start of decoded
    // buffer) or a *terminating* instruction (the previous function
    // ended on `ret` / `jmp` / `int3`-style padding, so the next
    // byte is a new function boundary). The previous version fired
    // on every mid-function `sub rsp, N` whose predecessor wasn't
    // specifically `push rbp` — e.g. a stack realignment after an
    // unrelated `xor eax, eax` would mis-label as a leaf frame
    // (audit M4).
    if ctx.abi == Abi::Win64
        && eq(mn, "sub")
        && op.split_once(',').is_some_and(|(a, _)| eq(a.trim(), "rsp"))
        && match ctx.prev {
            None => true,
            Some((pm, _)) => is_function_terminator(pm),
        }
    {
        return Some(PATTERN_WIN64_LEAF_FRAME);
    }

    // ── 4. Vtable indirect call ──────────────────────────────────────────
    //
    // Two-step pattern: load vtable pointer (`mov reg, [obj]`),
    // then call through a slot (`call [reg+slot]`). The signature
    // we match is the `call` step where the operand is
    // `[reg+disp]` with `disp >= 0` and base is a non-stack
    // register. Strip an optional `qword ptr` / `dword ptr` / etc.
    // size prefix so `call qword ptr [rax+0x10]` matches as well.
    if eq(mn, "call") {
        let trimmed = strip_size_prefix(op.trim());
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = &trimmed[1..trimmed.len() - 1];
            if let Some((base, _)) = inner.split_once('+')
                && !is_stack_or_ip(base.trim())
            {
                return Some(PATTERN_VTABLE_CALL);
            }
            // Also matches a bare `call [reg]` — slot 0 of a vtable.
            if !inner.contains('+')
                && !inner.contains('-')
                && !inner.contains(':')
                && !is_stack_or_ip(inner.trim())
            {
                return Some(PATTERN_VTABLE_CALL_SLOT0);
            }
        }
    }

    // ── 6. SEH4 / __security_cookie pattern (MSVC) ───────────────────────
    //
    // `mov reg, [__security_cookie]; xor reg, ebp; mov [rsp+...], reg`
    // — MSVC's `/GS` stack-canary load. We anchor on the
    // `__security_cookie` literal in the operand text so we don't
    // need full label-resolution.
    if eq(mn, "mov") && op.contains("__security_cookie") {
        return Some(PATTERN_SECURITY_COOKIE);
    }

    // ── 7. Atomic CAS (`lock cmpxchg`) ───────────────────────────────────
    //
    // The `lock` prefix is its own mnemonic in many disassemblers —
    // we match it as the previous instruction and `cmpxchg` as the
    // current one. Most modern decoders fold `lock cmpxchg` into a
    // single mnemonic, so also match the standalone form.
    if eq(mn, "cmpxchg") {
        return Some(PATTERN_ATOMIC_CAS);
    }
    if eq(mn, "lock")
        && let Some((next_m, _)) = ctx.next
        && eq(next_m, "cmpxchg")
    {
        return Some(PATTERN_ATOMIC_CAS);
    }

    // ── 8. Atomic RMW (`lock xadd`, `lock xchg`, `lock add`) ─────────────
    if eq(mn, "lock")
        && let Some((next_m, _)) = ctx.next
        && (eq(next_m, "xadd")
            || eq(next_m, "xchg")
            || eq(next_m, "add")
            || eq(next_m, "or")
            || eq(next_m, "and"))
    {
        return Some(PATTERN_ATOMIC_RMW);
    }

    // ── 9. CPU feature detection — `xor ecx, ecx; cpuid` / `mov eax, N; cpuid` ─
    if eq(mn, "cpuid") {
        return Some(PATTERN_CPUID_DETECT);
    }

    // ── 10. Indirect tail-call (`jmp [reg]` / `jmp reg`) — common in DLLs and trampolines ─
    if eq(mn, "jmp") {
        let trimmed = strip_size_prefix(op.trim());
        // Pure register form — must validate against the canonical
        // x86 register table (`is_canonical_x86_register`), NOT just
        // "≤ 4 alphanumerics". The previous loose match fired on bare
        // labels like `loop`, `exit`, `L1`, `L42` and on decimal
        // immediates like `1234` — all rendered as "Indirect tail-
        // jump" by the tooltip (audit H7).
        if is_canonical_x86_register(trimmed) {
            return Some(PATTERN_INDIRECT_TAIL_JMP);
        }
        // Memory indirect: `[reg]`, `[reg+disp]`, `[rip+disp]` — common
        // in IAT thunks (Win) and PLT stubs (ELF).
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = &trimmed[1..trimmed.len() - 1];
            // RIP/EIP-relative match needs case-insensitivity too —
            // uppercase emitters previously slipped through the
            // catch-all PATTERN_INDIRECT_TAIL_JMP arm.
            let inner_lower = inner.to_ascii_lowercase();
            if inner_lower.contains("rip") || inner_lower.contains("eip") {
                return Some(PATTERN_IAT_THUNK);
            }
            return Some(PATTERN_INDIRECT_TAIL_JMP);
        }
    }

    None
}

// ── Catalogue ────────────────────────────────────────────────────────────────

const PATTERN_PEB_WIN64: CompilerPattern = CompilerPattern {
    en: "Win64 PEB load: `gs:[0x60]` is the canonical pointer to the Process Environment Block — used to enumerate loaded modules / read PEB.BeingDebugged / etc. without calling an API.",
    ru: "Загрузка Win64 PEB: `gs:[0x60]` — канонический указатель на Process Environment Block — позволяет перечислить загруженные модули, прочитать PEB.BeingDebugged и т.д. без вызова API.",
    tiers: super::HintTiers {
        compact_en: "Win64 PEB load (gs:[0x60])",
        compact_ru: "Загрузка Win64 PEB (gs:[0x60])",
        educational_en: "The GS segment register on Win64 always points to the Thread Environment Block (TEB); offset `0x60` within the TEB is `ProcessEnvironmentBlock`, a pointer to the PEB. Shellcode and position-independent loaders use this instead of `GetModuleHandle` because it requires no imports and works at any privilege level. The PEB fields `Ldr.InMemoryOrderModuleList` (offset `0x18` into PEB) chains every loaded module's `LDR_DATA_TABLE_ENTRY` with its base address and name. MSVC, Clang, and GCC never emit this directly; it appears in hand-rolled shellcode, custom GetProcAddress stubs, and anti-debug checks reading `PEB.BeingDebugged` (offset `0x02`). Look nearby for a `mov reg, [reg+0x18]` (Ldr) followed by a `mov reg, [reg+0x20]` (InMemoryOrderModuleList Flink) chain-walk.",
        educational_ru: "Регистр GS на Win64 всегда указывает на Thread Environment Block (TEB); смещение `0x60` в TEB — это `ProcessEnvironmentBlock`, указатель на PEB. Шелл-код и позиционно-независимые загрузчики используют этот путь вместо `GetModuleHandle`, поскольку он не требует импортов и работает на любом уровне привилегий. Поля PEB `Ldr.InMemoryOrderModuleList` (смещение `0x18` в PEB) образуют цепочку `LDR_DATA_TABLE_ENTRY` для каждого загруженного модуля с базовым адресом и именем. MSVC, Clang и GCC никогда не генерируют это напрямую; паттерн встречается в ручном шелл-коде, самописных заглушках GetProcAddress и антиотладочных проверках поля `PEB.BeingDebugged` (смещение `0x02`). Рядом ищите цепочку `mov reg, [reg+0x18]` (Ldr) → `mov reg, [reg+0x20]` (Flink InMemoryOrderModuleList).",
    },
};

const PATTERN_PEB_WIN32: CompilerPattern = CompilerPattern {
    en: "Win32 PEB load: `fs:[0x30]` is the 32-bit equivalent of the Win64 PEB pointer (TEB.ProcessEnvironmentBlock).",
    ru: "Загрузка Win32 PEB: `fs:[0x30]` — 32-битный аналог указателя на PEB (TEB.ProcessEnvironmentBlock).",
    tiers: super::HintTiers {
        compact_en: "Win32 PEB load (fs:[0x30])",
        compact_ru: "Загрузка Win32 PEB (fs:[0x30])",
        educational_en: "On 32-bit Windows the FS segment register points to the Thread Information Block (TIB/TEB); offset `0x30` holds `TEB.ProcessEnvironmentBlock`, the 32-bit PEB pointer. This is the Win32 counterpart of the Win64 `gs:[0x60]` pattern and appears under identical circumstances: shellcode that avoids the import table, custom loaders, and debugger-detection routines. Under WoW64 (32-bit process on 64-bit Windows) the FS-based TEB is synthesised by `wow64cpu.dll` and `0x30` still works, making this idiom portable across both native 32-bit and WoW64 targets. MSVC, GCC, and Clang do not emit this in normal compilation; only the Windows CRT startup (e.g. `_GetPEBFromTEBBlock`) and hand-written position-independent code use it. Expect a subsequent `mov reg, [reg+0x0C]` (PEB.Ldr) and then linked-list traversal for module enumeration.",
        educational_ru: "В 32-битной Windows регистр FS указывает на Thread Information Block (TIB/TEB); смещение `0x30` содержит `TEB.ProcessEnvironmentBlock` — 32-битный указатель на PEB. Это 32-битный аналог паттерна Win64 `gs:[0x60]` и встречается в тех же сценариях: шелл-код без таблицы импортов, самописные загрузчики, детекция отладчика. В среде WoW64 (32-битный процесс на 64-битной Windows) TEB на основе FS синтезируется `wow64cpu.dll`, и смещение `0x30` работает одинаково в обоих случаях. MSVC, GCC и Clang не генерируют это при нормальной компиляции; паттерн характерен для CRT-стартапа и позиционно-независимого кода. Ожидайте далее `mov reg, [reg+0x0C]` (PEB.Ldr) и обход связного списка модулей.",
    },
};

const PATTERN_TEB_SELF_WIN64: CompilerPattern = CompilerPattern {
    en: "Win64 TEB self-pointer load: `gs:[0x30]` returns the address of the TEB itself, the standard way to grab a TEB pointer in compiler-generated code.",
    ru: "Self-указатель Win64 TEB: `gs:[0x30]` возвращает адрес самого TEB — стандартный способ получить TEB в компилируемом коде.",
    tiers: super::HintTiers {
        compact_en: "Win64 TEB self-ptr (gs:[0x30])",
        compact_ru: "Self-ptr Win64 TEB (gs:[0x30])",
        educational_en: "The GS-relative self-pointer at offset `0x30` (`TEB.NtTib.Self`) is a QWORD that holds the linear address of the TEB itself, allowing code to derive a normal pointer from a segment-relative base. The Windows kernel and the NTDLL loader emit this sequence (`mov rax, gs:[0x30]`) when they need to pass the TEB address to a function expecting a flat pointer rather than a GS-relative offset. MSVC exposes it through `NtCurrentTeb()` (an intrinsic on x64: `mov rax, gs:[30h]`). In compiled code it often precedes access to fields like `TEB.LastErrorValue` (`[teb+0x68]`), `TEB.ThreadId` (`[teb+0x48]`), or `TEB.StackLimit/StackBase`. Anti-debug routines read `TEB.NtTib.ExceptionList` via this path. Look for subsequent indexed dereferences off the loaded TEB pointer.",
        educational_ru: "Self-указатель по смещению `0x30` относительно GS (`TEB.NtTib.Self`) — это QWORD, хранящий линейный адрес самого TEB, что позволяет коду получить обычный указатель из сегментно-относительной базы. Ядро Windows и загрузчик NTDLL эмитируют эту последовательность (`mov rax, gs:[0x30]`), когда нужно передать адрес TEB функции, ожидающей плоский указатель. MSVC предоставляет это через `NtCurrentTeb()` (встроенная функция x64: `mov rax, gs:[30h]`). В компилируемом коде этому часто предшествует обращение к полям `TEB.LastErrorValue` (`[teb+0x68]`), `TEB.ThreadId` (`[teb+0x48]`) или `TEB.StackLimit/StackBase`. Антиотладочные процедуры читают `TEB.NtTib.ExceptionList` по этому пути. Ищите последующие индексированные разыменования от загруженного указателя TEB.",
    },
};

const PATTERN_TIB_SELF_WIN32: CompilerPattern = CompilerPattern {
    en: "Win32 TIB self-pointer load: `fs:[0x18]` returns the address of the TIB itself.",
    ru: "Self-указатель Win32 TIB: `fs:[0x18]` возвращает адрес самого TIB.",
    tiers: super::HintTiers {
        compact_en: "Win32 TIB self-ptr (fs:[0x18])",
        compact_ru: "Self-ptr Win32 TIB (fs:[0x18])",
        educational_en: "On 32-bit Windows offset `0x18` within the FS-addressed Thread Information Block (`NT_TIB.Self`) holds the linear 32-bit address of the TIB itself — a self-referential pointer seeded by the kernel during thread creation. Reading it converts the segment-relative view into a flat pointer usable anywhere. MSVC's `NtCurrentTeb()` compiles to exactly `mov eax, fs:[18h]`. Typical follow-on reads are `TIB.StackBase` at `+0x04`, `TIB.StackLimit` at `+0x08`, and `TEB.LastErrorValue` at `+0x34` (for `GetLastError` stubs). Anti-cheat / anti-debug code uses it to locate the stack bounds and check for hook trampolines. Under WoW64 the same offset is valid in the synthesised 32-bit TEB, so the idiom appears equally in native and emulated 32-bit paths.",
        educational_ru: "В 32-битной Windows смещение `0x18` в адресуемом через FS Thread Information Block (`NT_TIB.Self`) хранит линейный 32-битный адрес самого TIB — саморeferential указатель, инициализируемый ядром при создании потока. Его чтение преобразует сегментно-относительный вид в плоский указатель. MSVC `NtCurrentTeb()` компилируется именно в `mov eax, fs:[18h]`. Типичные последующие чтения: `TIB.StackBase` по `+0x04`, `TIB.StackLimit` по `+0x08`, `TEB.LastErrorValue` по `+0x34` (заглушки `GetLastError`). Античит и антиотладочный код применяют это для определения границ стека и обнаружения трамплинов хуков. В среде WoW64 смещение остаётся валидным в синтезируемом 32-битном TEB, поэтому идиома встречается в обоих путях.",
    },
};

const PATTERN_SEH_CHAIN_WIN32: CompilerPattern = CompilerPattern {
    en: "Win32 SEH chain access: `fs:[0]` is the head of the structured-exception-handler linked list. Reading it is part of `try`/`__try` setup; writing it installs a new handler.",
    ru: "Win32 SEH chain: `fs:[0]` — голова цепочки SEH-обработчиков. Чтение — настройка `try`/`__try`; запись — установка нового обработчика.",
    tiers: super::HintTiers {
        compact_en: "Win32 SEH chain head (fs:[0])",
        compact_ru: "Голова цепи SEH Win32 (fs:[0])",
        educational_en: "On 32-bit Windows `fs:[0]` (`TIB.ExceptionList`) holds a pointer to the head of the per-thread SEH handler linked list; each node is an `EXCEPTION_REGISTRATION_RECORD { prev, handler }`. Reading this value is the first step of saving the old chain head before installing a new handler — the full install sequence is: save old head (`mov reg, fs:[0]`), push the handler address and old head onto the stack, then write `esp` back to `fs:[0]` (see PATTERN_SEH_INSTALL). MSVC emits this for every `__try` / C++ `try` block in non-64-bit mode. The chain is also the primary target of SEH-based anti-debug tricks (exception swallowing) and SafeSEH bypass exploitation. On Win64 all SEH metadata is out-of-band (`.pdata` / `.xdata` tables), so this pattern only appears in 32-bit code or WoW64 stubs.",
        educational_ru: "В 32-битной Windows `fs:[0]` (`TIB.ExceptionList`) содержит указатель на голову потокового связного списка SEH-обработчиков; каждый узел — `EXCEPTION_REGISTRATION_RECORD { prev, handler }`. Чтение этого значения — первый шаг сохранения старой головы цепочки перед установкой нового обработчика. Полная последовательность установки: сохранить старую голову (`mov reg, fs:[0]`), поместить адрес обработчика и старую голову в стек, затем записать `esp` обратно в `fs:[0]` (см. PATTERN_SEH_INSTALL). MSVC генерирует это для каждого `__try` / C++ `try` в не-64-битном режиме. Цепочка является основной мишенью SEH-антиотладочных трюков (поглощение исключений) и эксплуатации обхода SafeSEH. На Win64 все метаданные SEH вынесены во внеполосные таблицы (`.pdata` / `.xdata`), поэтому паттерн встречается только в 32-битном коде или заглушках WoW64.",
    },
};

const PATTERN_CHKSTK: CompilerPattern = CompilerPattern {
    en: "Stack probe (`__chkstk`): the function is about to allocate more than one page on the stack — `__chkstk` walks the range page by page to ensure the OS commits memory and the guard page fires correctly.",
    ru: "Stack probe (`__chkstk`): функция собирается выделить на стеке больше одной страницы — `__chkstk` пройдёт диапазон постранично, чтобы ОС зафиксировала память и сработала guard-страница.",
    tiers: super::HintTiers {
        compact_en: "Stack probe call (__chkstk)",
        compact_ru: "Зондирование стека (__chkstk)",
        educational_en: "The Windows memory manager keeps only the topmost page of a thread's stack committed and uses a guard page immediately below to detect growth. If a function jumps past the guard in one `sub rsp, N` it causes an access violation instead of triggering the guard. `__chkstk` (or `_alloca_probe` on older MSVC) fixes this: it probes every 4096-byte page between the old RSP and the new allocation boundary, touching each with a write. The caller loads the desired allocation size in EAX before the `call`; `__chkstk` adjusts RSP accordingly and returns. MSVC emits this for any stack frame larger than one page (4096 bytes); Clang-cl follows the same ABI when targeting Windows. GCC for Linux instead relies on SIGBUS / `mmap` with `MAP_GROWSDOWN` and has no equivalent helper. Nearby code should show `mov eax, <frame-size>; call __chkstk; sub rsp, rax`.",
        educational_ru: "Менеджер памяти Windows держит закомиченной только верхнюю страницу стека потока и использует guard-страницу непосредственно ниже для обнаружения роста. Если функция перепрыгивает guard-страницу единственным `sub rsp, N`, возникает access violation вместо штатного расширения стека. `__chkstk` (или `_alloca_probe` в старом MSVC) исправляет это: он зондирует каждую страницу в 4096 байт между старым RSP и новой границей выделения, касаясь каждой записью. Перед вызовом в EAX загружается требуемый размер выделения; `__chkstk` корректирует RSP соответственно. MSVC генерирует это для любого фрейма стека более одной страницы (4096 байт); Clang-cl следует тому же ABI на Windows. GCC под Linux полагается на SIGBUS / `mmap` с `MAP_GROWSDOWN` и не имеет аналогичного вспомогательного вызова. В окружающем коде ищите: `mov eax, <размер-фрейма>; call __chkstk; sub rsp, rax`.",
    },
};

const PATTERN_WIN64_LEAF_FRAME: CompilerPattern = CompilerPattern {
    en: "Win64 leaf-function frame: `sub rsp, N` without a preceding `push rbp` — the function uses no frame pointer and won't need to be unwound dynamically (typical for small leaf helpers).",
    ru: "Win64 leaf-функция: `sub rsp, N` без предшествующего `push rbp` — функция не использует frame-указатель и не требует динамической раскрутки (типично для маленьких leaf-хелперов).",
    tiers: super::HintTiers {
        compact_en: "Win64 leaf frame (sub rsp,N no rbp)",
        compact_ru: "Win64 leaf-фрейм (sub rsp,N без rbp)",
        educational_en: "The Win64 ABI distinguishes frame functions (which save RBP and have `.pdata` unwind records) from leaf functions (which never call out and carry no unwind info). A leaf function opens with `sub rsp, N` — reserving shadow space and any locals — without saving RBP, because the OS unwinder can recover RSP purely from the static `.pdata` entry (or, for true leaves with N=0, needs no entry at all). MSVC emits this for any function it classifies as a leaf: no nested calls, no exceptions, no SEH. Clang and GCC follow the same Win64 unwind ABI. The `N` is typically 0x20 (32 bytes of shadow space) for functions that make no further calls; larger values indicate local variable spill areas. Absence of frame-pointer chaining means WinDbg `k` and RtlVirtualUnwind must rely on the static unwind table — breakage here (missing `.pdata`) causes `???` frames.",
        educational_ru: "Win64 ABI разделяет функции с фреймом (сохраняющие RBP и имеющие записи раскрутки `.pdata`) и leaf-функции (никогда не делающие вызовов, без unwind-информации). Leaf-функция открывается `sub rsp, N` — резервируя shadow space и локальные переменные — без сохранения RBP, поскольку анвиндер ОС может восстановить RSP исключительно из статической записи `.pdata` (или при N=0 запись вовсе не нужна). MSVC генерирует это для любой функции, классифицируемой как leaf: без вложенных вызовов, исключений и SEH. Clang и GCC следуют тому же Win64 ABI раскрутки. N обычно равно 0x20 (32 байта shadow space) для функций, не делающих дальнейших вызовов; большие значения указывают на области spill локальных переменных. Отсутствие цепочки frame-pointer означает, что WinDbg `k` и RtlVirtualUnwind должны опираться на статическую таблицу раскрутки — при её отсутствии (нет `.pdata`) возникают фреймы `???`.",
    },
};

const PATTERN_VTABLE_CALL: CompilerPattern = CompilerPattern {
    en: "Vtable indirect call: `call [reg+slot]` — invoking a virtual method through the vtable pointer in `reg`. The slot offset / 8 is the method index in the vtable layout.",
    ru: "Косвенный вызов через vtable: `call [reg+slot]` — вызов виртуального метода через указатель на vtable в `reg`. `slot` / 8 — индекс метода в раскладке vtable.",
    tiers: super::HintTiers {
        compact_en: "Vtable indirect call [reg+slot]",
        compact_ru: "Косвенный вызов vtable [reg+slot]",
        educational_en: "Every C++ virtual method call through an object pointer — `obj->Foo()` where `Foo` is `virtual` — compiles to a three-step sequence: load the vtable pointer from `[obj]` (the first hidden field), load the method pointer from `[vtable+slot]`, then `call` through it. The `slot` is the byte offset within the vtable; dividing by 8 (x64) or 4 (x86) gives the zero-based method index in declaration order. MSVC, Clang, and GCC all emit this pattern; the only difference is whether they fold the load into the call operand (`call [rcx+0x18]`) or use an intermediate register. Look to the preceding instruction for `mov reg, [obj_reg]` (vtable load); that register is the one indexed here. Multiple inheritance and virtual bases add adjuster thunks between the call site and the actual implementation, shifting `this` before dispatch.",
        educational_ru: "Каждый вызов виртуального метода C++ через указатель на объект — `obj->Foo()` где `Foo` является `virtual` — компилируется в трёхшаговую последовательность: загрузить указатель vtable из `[obj]` (первое скрытое поле), загрузить указатель метода из `[vtable+slot]`, затем `call` через него. `slot` — байтовое смещение в vtable; деление на 8 (x64) или 4 (x86) даёт нуль-базированный индекс метода в порядке объявления. MSVC, Clang и GCC все генерируют этот паттерн; единственное отличие — сворачивают ли они загрузку в операнд call (`call [rcx+0x18]`) или используют промежуточный регистр. В предшествующей инструкции ищите `mov reg, [obj_reg]` (загрузка vtable); именно этот регистр индексируется здесь. Множественное наследование и виртуальные базы добавляют thunk-корректоры между точкой вызова и реализацией, сдвигая `this` перед диспатчем.",
    },
};

const PATTERN_VTABLE_CALL_SLOT0: CompilerPattern = CompilerPattern {
    en: "Vtable slot-0 call: `call [reg]` — invoking the first virtual method (or the destructor in some layouts) through the vtable pointer in `reg`.",
    ru: "Vtable slot-0: `call [reg]` — вызов первого виртуального метода (или деструктора в некоторых раскладках) через указатель на vtable в `reg`.",
    tiers: super::HintTiers {
        compact_en: "Vtable slot-0 call [reg]",
        compact_ru: "Вызов vtable slot-0 [reg]",
        educational_en: "A `call [reg]` where `reg` holds a vtable pointer targets slot 0 — the first function pointer entry in the vtable array. In MSVC and Itanium ABI layouts the virtual destructor occupies slot 0 (with the deleting destructor at slot 1 in MSVC), making this pattern particularly common in destructor dispatch and `delete` statements. In COM interfaces (`IUnknown`, etc.) slot 0 is `QueryInterface`, slot 1 is `AddRef`, slot 2 is `Release`. Recognising slot-0 dispatch narrows the candidate method to a very short list; look at the declared interface or class hierarchy to identify it precisely. The preceding `mov reg, [obj_reg]` loads the vtable pointer from the object's first field — the base of the vtable array. This pattern also appears in Rust trait object calls when the first vtable entry is the target method.",
        educational_ru: "Вызов `call [reg]`, где `reg` содержит указатель vtable, адресует слот 0 — первую запись указателя функции в массиве vtable. В раскладках MSVC и Itanium ABI виртуальный деструктор занимает слот 0 (с deleting-деструктором в слоте 1 у MSVC), что делает этот паттерн особенно распространённым при диспетчеризации деструктора и в выражениях `delete`. В COM-интерфейсах (`IUnknown` и др.) слот 0 — `QueryInterface`, слот 1 — `AddRef`, слот 2 — `Release`. Распознавание диспатча в слот-0 сужает список кандидатов до очень короткого; для точной идентификации нужно взглянуть на объявленный интерфейс или иерархию классов. Предшествующий `mov reg, [obj_reg]` загружает указатель vtable из первого поля объекта — начала массива vtable. Паттерн также встречается в Rust trait-object вызовах, когда первая запись vtable — целевой метод.",
    },
};

const PATTERN_SEH_INSTALL_WIN32: CompilerPattern = CompilerPattern {
    en: "Win32 SEH frame install: `mov fs:[0], esp` links a new exception-handler record into the SEH chain head — this is the closing step of a `try`/`__try` setup sequence.",
    ru: "Установка SEH-фрейма (Win32): `mov fs:[0], esp` подвязывает новую запись обработчика в голову цепочки SEH — финальный шаг настройки `try`/`__try`.",
    tiers: super::HintTiers {
        compact_en: "SEH frame install (mov fs:[0], esp)",
        compact_ru: "Установка SEH-фрейма (mov fs:[0], esp)",
        educational_en: "The classic Win32 `__try` / C++ `try` prologue pushes an `EXCEPTION_REGISTRATION_RECORD` onto the stack and then links it into the chain by writing ESP to `fs:[0]`. The full sequence (emitted by MSVC in 32-bit mode) is: `push <handler_addr>; push dword ptr fs:[0]; mov fs:[0], esp`. The two pushed values form the record — `prev` (old chain head) and `handler` (the filter/handler function pointer). When an exception fires the OS walks `TIB.ExceptionList` calling each handler in turn. SafeSEH (linker flag `/SAFESEH`) validates handlers at dispatch time against a compile-time whitelist stored in `.sxdata`, making handler-address forgery harder. Look after this instruction for the function body's guarded region; the matching uninstall (`mov fs:[0], <saved>`) marks the end of the `__try` scope.",
        educational_ru: "Классический пролог Win32 `__try` / C++ `try` помещает `EXCEPTION_REGISTRATION_RECORD` в стек, затем связывает его в цепочку записью ESP в `fs:[0]`. Полная последовательность (генерируемая MSVC в 32-битном режиме): `push <handler_addr>; push dword ptr fs:[0]; mov fs:[0], esp`. Два помещённых значения формируют запись — `prev` (старая голова цепочки) и `handler` (указатель функции-фильтра/обработчика). При возникновении исключения ОС обходит `TIB.ExceptionList`, вызывая каждый обработчик по очереди. SafeSEH (флаг компоновщика `/SAFESEH`) проверяет адреса обработчиков при диспатче по compile-time белому списку в `.sxdata`, затрудняя подделку адреса обработчика. После этой инструкции ищите охраняемый регион тела функции; соответствующее снятие (`mov fs:[0], <сохранённое>`) обозначает конец области `__try`.",
    },
};

const PATTERN_SEH_UNINSTALL_WIN32: CompilerPattern = CompilerPattern {
    en: "Win32 SEH frame removal: a value other than `esp` is being written to `fs:[0]` — the previous handler is being restored when leaving a `try`/`__try` scope.",
    ru: "Снятие SEH-фрейма (Win32): в `fs:[0]` пишется значение, отличное от `esp` — восстанавливается предыдущий обработчика при выходе из `try`/`__try`.",
    tiers: super::HintTiers {
        compact_en: "SEH frame uninstall (restore fs:[0])",
        compact_ru: "Снятие SEH-фрейма (восстановление fs:[0])",
        educational_en: "On exit from a Win32 `__try` or C++ `try` scope MSVC pops the `EXCEPTION_REGISTRATION_RECORD` pushed during entry and restores the previous chain head into `fs:[0]`. The typical form is `mov eax, [ebp-<offset>]; mov fs:[0], eax` where `[ebp-<offset>]` was where the old `TIB.ExceptionList` value was saved. Unlike the install step (where ESP is written, making the stack top the new record head), here a register or memory operand holds the saved old value. Absence of a matching uninstall for every install is an indicator of abnormal flow (exception swallowing, unbalanced `longjmp`, or obfuscation). In hand-written shellcode this uninstall is sometimes omitted intentionally to leave a rogue handler in the chain as a persistence or anti-analysis mechanism.",
        educational_ru: "При выходе из области Win32 `__try` или C++ `try` MSVC извлекает `EXCEPTION_REGISTRATION_RECORD`, помещённый при входе, и восстанавливает предыдущую голову цепочки в `fs:[0]`. Типичная форма: `mov eax, [ebp-<смещение>]; mov fs:[0], eax`, где `[ebp-<смещение>]` — место, где сохранялось старое значение `TIB.ExceptionList`. В отличие от шага установки (где записывается ESP, делая вершину стека новой головой записи), здесь регистр или операнд памяти содержит сохранённое старое значение. Отсутствие соответствующего снятия для каждой установки — признак нестандартного потока (поглощение исключений, несбалансированный `longjmp` или обфускация). В ручном шелл-коде это снятие иногда намеренно пропускается, оставляя фиктивный обработчик в цепочке как механизм персистентности или антианализа.",
    },
};

const PATTERN_SECURITY_COOKIE: CompilerPattern = CompilerPattern {
    en: "MSVC `/GS` stack canary: `__security_cookie` is loaded into a register, mixed with the frame pointer (or RBP), and stashed on the stack — a tampering check reruns the mix on epilogue and `__report_gsfailure`s on mismatch.",
    ru: "MSVC `/GS` stack canary: `__security_cookie` загружается в регистр, смешивается с frame-указателем (или RBP) и сохраняется на стеке — на эпилоге смешение повторяется и при несовпадении вызывается `__report_gsfailure`.",
    tiers: super::HintTiers {
        compact_en: "MSVC /GS stack canary (__security_cookie)",
        compact_ru: "MSVC /GS канарейка стека (__security_cookie)",
        educational_en: "MSVC's `/GS` (Buffer Security Check) option instruments functions that have local arrays or other spill-unsafe locals. During the prologue `__security_cookie` (a process-wide random QWORD/DWORD initialised by the CRT) is XORed with RBP (x64) or EBP (x86) and stored just above the saved return address on the stack. The epilogue recomputes the XOR, compares with the stored value, and calls `__report_gsfailure` (which terminates the process) if they differ. This catches linear stack overflows that overwrite the return address but must cross the canary. Bypass techniques include overwrites that skip the canary slot, format-string leaks that disclose the cookie value, and overwriting exception-handler records below the canary. Clang with `-fstack-protector` / GCC with `-fstack-protector-strong` emit a conceptually similar but ABI-different pattern using `__stack_chk_guard`. Look for `xor reg, rbp` immediately after the cookie load, and `xor reg, rbp; call __security_check_cookie` in the epilogue.",
        educational_ru: "Опция MSVC `/GS` (Buffer Security Check) инструментирует функции с локальными массивами или другими небезопасными для разлива локальными переменными. В прологе `__security_cookie` (общий для процесса случайный QWORD/DWORD, инициализируемый CRT) XOR-ится с RBP (x64) или EBP (x86) и сохраняется чуть выше сохранённого адреса возврата в стеке. Эпилог повторно вычисляет XOR, сравнивает с сохранённым значением и вызывает `__report_gsfailure` (завершающий процесс) при несовпадении. Это перехватывает линейные переполнения стека, перезаписывающие адрес возврата, но вынужденные пересекать канарейку. Техники обхода включают перезапись, пропускающую слот канарейки, утечки через format-string, раскрывающие значение cookie, и перезапись записей обработчика исключений ниже канарейки. Clang с `-fstack-protector` / GCC с `-fstack-protector-strong` генерируют концептуально схожий, но ABI-отличный паттерн с `__stack_chk_guard`. В прологе ищите `xor reg, rbp` сразу после загрузки cookie, в эпилоге — `xor reg, rbp; call __security_check_cookie`.",
    },
};

const PATTERN_ATOMIC_CAS: CompilerPattern = CompilerPattern {
    en: "Atomic compare-and-swap: `lock cmpxchg` is the foundation of every lock-free CAS-based primitive (mutexes, atomic refcounts, hazard pointers).",
    ru: "Атомарный compare-and-swap: `lock cmpxchg` — фундамент всех lock-free CAS-операций (мьютексы, атомарные refcount'ы, hazard pointers).",
    tiers: super::HintTiers {
        compact_en: "Lock-prefixed CAS (lock cmpxchg)",
        compact_ru: "Lock-префиксный CAS (lock cmpxchg)",
        educational_en: "The `lock cmpxchg` instruction atomically compares the value at the memory destination with RAX/EAX/AX/AL; if equal it stores the source register value there, otherwise it loads the memory value into the accumulator — the classic compare-and-swap primitive. The `lock` prefix asserts the bus lock (or cache-line lock on modern CPUs) for the duration, making the read-compare-write sequence indivisible. It is the hardware implementation behind C++ `std::atomic::compare_exchange_strong/weak`, Rust `AtomicX::compare_exchange`, and the `_InterlockedCompareExchange*` intrinsic family in Windows. A retry loop (`cmp; jne; ...`) surrounding this instruction implements optimistic lock-free algorithms. On x86 `cmpxchg` requires the expected value in AL/AX/EAX/RAX — look for a `mov rax, <expected>` just before. `cmpxchg8b` / `cmpxchg16b` are the double-wide variants used for 128-bit atomics and ABA-problem-avoiding tagged pointers.",
        educational_ru: "Инструкция `lock cmpxchg` атомарно сравнивает значение в памяти назначения с RAX/EAX/AX/AL; при совпадении записывает туда значение регистра-источника, иначе загружает значение из памяти в аккумулятор — классический примитив compare-and-swap. Префикс `lock` удерживает блокировку шины (или блокировку строки кэша на современных CPU) на всё время операции, делая последовательность чтение-сравнение-запись неделимой. Это аппаратная реализация C++ `std::atomic::compare_exchange_strong/weak`, Rust `AtomicX::compare_exchange` и семейства интринсиков `_InterlockedCompareExchange*` в Windows. Цикл повтора (`cmp; jne; ...`) вокруг этой инструкции реализует оптимистичные lock-free алгоритмы. На x86 `cmpxchg` требует ожидаемое значение в AL/AX/EAX/RAX — ищите `mov rax, <ожидаемое>` непосредственно перед. `cmpxchg8b` / `cmpxchg16b` — двойные варианты для 128-битных атомиков и тегированных указателей, решающих проблему ABA.",
    },
};

const PATTERN_ATOMIC_RMW: CompilerPattern = CompilerPattern {
    en: "Atomic read-modify-write — `lock`-prefixed RMW under the hood of every `Atomic{Add,Or,And,Xchg}` operation in C++/Rust.",
    ru: "Атомарный read-modify-write — `lock`-префиксная RMW под капотом любых `Atomic{Add,Or,And,Xchg}` в C++/Rust.",
    tiers: super::HintTiers {
        compact_en: "Lock-prefixed atomic RMW",
        compact_ru: "Lock-префиксный атомарный RMW",
        educational_en: "The `lock` prefix turns `add`, `or`, `and`, `xchg`, and `xadd` into indivisible read-modify-write operations on the memory operand. `lock xadd` swaps the register and memory values before adding — it is the direct hardware backing for `fetch_add` (C++ `std::atomic::fetch_add`, Rust `AtomicX::fetch_add`, Win32 `_InterlockedExchangeAdd`). `lock xchg` needs no explicit `lock` because `xchg` with a memory operand is implicitly locked on x86; many compilers still emit the prefix for clarity. `lock add` / `lock or` / `lock and` map to `fetch_add(n)`, `fetch_or(n)`, `fetch_and(n)` but throw away the old value (ZF/CF flags still set). `xchg` without the destination value returned is used for `store(seq_cst)`. The absence of a `ret` from the value (`lock add` vs `lock xadd`) is the only difference between a store RMW and a fetch RMW at the instruction level — look for whether a register capturing the old value appears after the instruction.",
        educational_ru: "Префикс `lock` превращает `add`, `or`, `and`, `xchg` и `xadd` в неделимые операции чтения-изменения-записи над операндом в памяти. `lock xadd` меняет местами регистр и значение в памяти перед сложением — это прямая аппаратная поддержка `fetch_add` (C++ `std::atomic::fetch_add`, Rust `AtomicX::fetch_add`, Win32 `_InterlockedExchangeAdd`). `lock xchg` не требует явного `lock`, поскольку `xchg` с операндом в памяти неявно заблокирован на x86; многие компиляторы всё равно пишут префикс для ясности. `lock add` / `lock or` / `lock and` соответствуют `fetch_add(n)`, `fetch_or(n)`, `fetch_and(n)`, но отбрасывают старое значение (флаги ZF/CF всё равно устанавливаются). `xchg` без возврата старого значения применяется для `store(seq_cst)`. Единственное различие между RMW-хранением и fetch-RMW на уровне инструкции — присутствует ли регистр, захватывающий старое значение после инструкции: ищите, используется ли исходный регистр `xadd` или память после `lock add`.",
    },
};

const PATTERN_CPUID_DETECT: CompilerPattern = CompilerPattern {
    en: "CPU-feature / vendor detection: the leaf is selected by EAX (and ECX for some extended leaves), the answer comes back in EAX/EBX/ECX/EDX. Anti-VM checks read leaves 0x40000000+ for hypervisor vendor strings.",
    ru: "Определение CPU / vendor'а: лист выбирается через EAX (а для расширенных — и через ECX), результат — в EAX/EBX/ECX/EDX. Анти-VM проверки читают листы 0x40000000+ ради vendor-строк гипервизора.",
    tiers: super::HintTiers {
        compact_en: "CPUID feature/vendor probe",
        compact_ru: "CPUID-зондирование функций/vendor",
        educational_en: "The `cpuid` instruction queries the processor for structural information; the leaf is selected by EAX (and ECX for sub-leaves). Common leaves: `0` = max leaf and vendor string (EBX/ECX/EDX encode 'GenuineIntel' or 'AuthenticAMD'); `1` = feature bits (ECX bit 5 = VMX, bit 31 = hypervisor present); `7/0` = extended features (AVX-512, SGX, etc.); `0x80000001` = AMD extended features. Malware and DRM routinely query `CPUID.1:ECX[31]` (hypervisor bit) and leaf `0x40000000` (hypervisor vendor ID) to detect virtual machines. Compilers emit `cpuid` for `__cpuid` / `__cpuidex` intrinsic calls and for `std::hardware_destructive_interference_size`. Look at the `mov eax, <leaf>` and optional `xor ecx, ecx` / `mov ecx, <sub-leaf>` immediately before to understand what is being queried; then trace EAX/EBX/ECX/EDX after to see which feature bits the code tests.",
        educational_ru: "Инструкция `cpuid` запрашивает у процессора структурную информацию; лист выбирается через EAX (и ECX для подлистов). Распространённые листы: `0` = максимальный лист и строка vendor (EBX/ECX/EDX кодируют 'GenuineIntel' или 'AuthenticAMD'); `1` = биты функций (ECX бит 5 = VMX, бит 31 = гипервизор присутствует); `7/0` = расширенные функции (AVX-512, SGX и т.д.); `0x80000001` = расширенные функции AMD. Вредоносное ПО и DRM регулярно проверяют `CPUID.1:ECX[31]` (бит гипервизора) и лист `0x40000000` (идентификатор vendor гипервизора) для обнаружения виртуальных машин. Компиляторы генерируют `cpuid` для интринсиков `__cpuid` / `__cpuidex` и для `std::hardware_destructive_interference_size`. Смотрите на `mov eax, <лист>` и опциональный `xor ecx, ecx` / `mov ecx, <подлист>` непосредственно перед, чтобы понять запрашиваемое; затем отслеживайте EAX/EBX/ECX/EDX после для определения тестируемых бит функций.",
    },
};

const PATTERN_INDIRECT_TAIL_JMP: CompilerPattern = CompilerPattern {
    en: "Indirect tail-jump: `jmp reg` or `jmp [reg+disp]` — the function is forwarding control without a return record. Common in trampolines, dispatch tables, and thunk wrappers.",
    ru: "Косвенный tail-jump: `jmp reg` или `jmp [reg+disp]` — функция передаёт управление дальше без записи возврата. Типично для трамплинов, dispatch-таблиц и thunk-обёрток.",
    tiers: super::HintTiers {
        compact_en: "Indirect tail-jump (jmp reg/[mem])",
        compact_ru: "Косвенный tail-jump (jmp reg/[mem])",
        educational_en: "An indirect `jmp reg` or `jmp [reg+disp]` at the end of a function transfers control without pushing a return address — the tail-call optimisation at the binary level. The destination is computed at runtime (unlike a direct `jmp label`), so cross-reference resolution requires dynamic analysis or pointer analysis. Common sites: trampoline stubs that patch `rax` to the real target then tail-jump; virtual dispatch on already-loaded vtable pointers (`jmp rax`); switch/jump-table dispatch (`jmp [rax+rdx*8]` where a base address in rax and index in rdx select a case); and DLL forwarding stubs. In hook frameworks a `jmp rax` after loading the hook trampoline address is the standard five-byte hot-patch relay. The preceding instructions that load the target register are the key to identifying the dispatch strategy — a table-relative load vs. a register already set by the caller vs. a computed function pointer.",
        educational_ru: "Косвенный `jmp reg` или `jmp [reg+disp]` в конце функции передаёт управление без помещения адреса возврата — оптимизация tail-call на уровне машинного кода. Адрес назначения вычисляется в рантайме (в отличие от прямого `jmp label`), поэтому разрешение перекрёстных ссылок требует динамического анализа или анализа указателей. Типичные места: trampoline-заглушки, патчащие `rax` реальным адресом затем tail-прыгающие; виртуальный диспатч по уже загруженным vtable-указателям (`jmp rax`); диспатч switch/jump-таблицы (`jmp [rax+rdx*8]`, где базовый адрес в rax и индекс в rdx выбирают case); заглушки перенаправления DLL. В hook-фреймворках `jmp rax` после загрузки адреса trampoline — стандартный пятибайтовый горячий релей. Предшествующие инструкции, загружающие целевой регистр — ключ к идентификации стратегии диспатча: загрузка из таблицы vs. регистр уже установлен вызывающим vs. вычисленный указатель функции.",
    },
};

const PATTERN_IAT_THUNK: CompilerPattern = CompilerPattern {
    en: "IAT / GOT thunk: `jmp [rip+disp]` (Win64 IAT) or `jmp [eip+disp]` / `jmp ds:[label]` (Win32 IAT, ELF GOT) — the import address table lookup that lands in the imported function. Tail-call style.",
    ru: "IAT / GOT thunk: `jmp [rip+disp]` (Win64 IAT) или `jmp [eip+disp]` / `jmp ds:[label]` (Win32 IAT, ELF GOT) — переход по таблице импортов в импортируемую функцию. Tail-call стиль.",
    tiers: super::HintTiers {
        compact_en: "IAT/GOT thunk (jmp [rip+disp])",
        compact_ru: "IAT/GOT-thunk (jmp [rip+disp])",
        educational_en: "When a PE binary calls an imported function the linker generates a small thunk stub containing a single `jmp [rip+<IAT-slot>]` (Win64) or `jmp ds:[<IAT-slot>]` (Win32). The `rip+disp` or absolute address targets the IAT slot — a pointer-width cell filled by the loader with the resolved address of the imported function. On first call under lazy-binding (not used on Windows but standard in ELF PLT stubs) the slot initially points back into the PLT resolver; on Windows all IAT slots are resolved eagerly at load time. The thunk exists because inter-DLL calls don't use direct `call` — the target address isn't known at link time. IAT hooking patches the pointer in this cell to redirect calls: detecting a mismatch between the expected module range and the pointer value reveals hooks. Disassemblers often annotate `jmp [rip+N]` as `jmp <ImportedFunctionName>` when `.idata` section symbols are present.",
        educational_ru: "Когда PE-бинарник вызывает импортированную функцию, компоновщик генерирует небольшую thunk-заглушку с единственным `jmp [rip+<IAT-слот>]` (Win64) или `jmp ds:[<IAT-слот>]` (Win32). `rip+disp` или абсолютный адрес указывает на слот IAT — ячейку шириной указателя, заполняемую загрузчиком разрешённым адресом импортированной функции. При первом вызове с ленивым связыванием (не используется в Windows, но стандартно в ELF PLT-заглушках) слот изначально указывает обратно в PLT-резольвер; в Windows все слоты IAT разрешаются немедленно при загрузке. Thunk существует потому, что межDLL-вызовы не используют прямой `call` — адрес назначения неизвестен во время компоновки. IAT-хукинг патчит указатель в этой ячейке для перенаправления вызовов: обнаружение несоответствия между ожидаемым диапазоном модуля и значением указателя выявляет хуки. Дизассемблеры часто аннотируют `jmp [rip+N]` как `jmp <ИмяИмпортированнойФункции>` при наличии символов секции `.idata`.",
    },
};

// ── Helpers ──────────────────────────────────────────────────────────────────

#[inline]
fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn is_stack_or_ip(reg: &str) -> bool {
    matches!(
        reg.trim().to_ascii_lowercase().as_str(),
        "rsp" | "esp" | "sp" | "rbp" | "ebp" | "bp" | "rip" | "eip",
    )
}

/// Whether `mn` is a control-flow instruction that ends a function /
/// basic block on a typical x86 boundary — used by the leaf-frame
/// recogniser to decide whether the current `sub rsp, N` is at a
/// genuine function start.
fn is_function_terminator(mn: &str) -> bool {
    matches!(
        mn.to_ascii_lowercase().as_str(),
        "ret"
            | "retn"
            | "retf"
            | "iret"
            | "iretd"
            | "iretq"
            | "sysret"
            | "sysexit"
            | "jmp"
            | "ud2"
            | "int3"
            | "hlt"
    )
}

/// Strip a leading `qword ptr` / `dword ptr` / `word ptr` / `byte ptr`
/// / `xmmword ptr` / `ymmword ptr` size hint that disassemblers (e.g.
/// MSVC `dumpbin`, IDA, Capstone with explicit-size mode) prepend to
/// memory operands. Returns the operand without the prefix and any
/// surrounding whitespace; idempotent if no prefix is present.
fn strip_size_prefix(op: &str) -> &str {
    let lower = op.trim_start();
    for prefix in [
        "qword ptr ",
        "dword ptr ",
        "word ptr ",
        "byte ptr ",
        "xmmword ptr ",
        "ymmword ptr ",
        "zmmword ptr ",
        "tbyte ptr ",
        "fword ptr ",
    ] {
        if lower.len() >= prefix.len() && lower[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return lower[prefix.len()..].trim_start();
        }
    }
    lower
}

/// Like `op.contains(needle)` but tolerant of a leading size hint
/// (`dword ptr fs:[0]` still matches the `fs:[0]` needle even though
/// the literal substring is preceded by `dword ptr `). Used by the
/// SEH frame matcher.
fn contains_after_size_prefix(op: &str, needle: &str) -> bool {
    op.contains(needle) || strip_size_prefix(op).contains(needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        prev: Option<(&'a str, &'a str)>,
        cur: (&'a str, &'a str),
        next: Option<(&'a str, &'a str)>,
        abi: Abi,
    ) -> CompilerContext<'a> {
        CompilerContext {
            prev,
            current: cur,
            next,
            abi,
        }
    }

    #[test]
    fn detects_peb_win64() {
        let p = detect(&ctx(None, ("mov", "rax, gs:[0x60]"), None, Abi::Win64)).unwrap();
        assert!(p.en.contains("PEB"));
        assert!(p.ru.contains("PEB"));
    }

    #[test]
    fn detects_peb_win32() {
        let p = detect(&ctx(None, ("mov", "eax, fs:[0x30]"), None, Abi::Cdecl)).unwrap();
        assert!(p.en.contains("Win32 PEB"));
    }

    #[test]
    fn detects_chkstk() {
        let p = detect(&ctx(None, ("call", "__chkstk"), None, Abi::Win64)).unwrap();
        assert!(p.en.contains("Stack probe"));
    }

    #[test]
    fn detects_win64_leaf_frame_at_function_start() {
        // `prev = None` — start of decoded buffer; `sub rsp, N` is
        // the canonical leaf-function opener.
        let p = detect(&ctx(None, ("sub", "rsp, 0x28"), None, Abi::Win64)).unwrap();
        assert!(p.en.contains("leaf-function"));
    }

    #[test]
    fn detects_win64_leaf_frame_after_previous_ret() {
        // After a previous function's `ret`, the next `sub rsp, N`
        // begins a fresh function — also a valid leaf frame.
        let p = detect(&ctx(
            Some(("ret", "")),
            ("sub", "rsp, 0x28"),
            None,
            Abi::Win64,
        ))
        .unwrap();
        assert!(p.en.contains("leaf-function"));
    }

    #[test]
    fn does_not_misclassify_mid_function_stack_adjust_as_leaf() {
        // `xor eax, eax; sub rsp, 0x28` mid-function is a stack
        // realignment / temporary spill area, NOT a leaf-function
        // opening. Audit M4 — the previous code mis-fired here.
        let p = detect(&ctx(
            Some(("xor", "eax, eax")),
            ("sub", "rsp, 0x28"),
            None,
            Abi::Win64,
        ));
        assert!(
            p.is_none(),
            "mid-function sub rsp must not match leaf frame"
        );
    }

    #[test]
    fn does_not_misclassify_classic_prologue_as_leaf() {
        // `push rbp` then `sub rsp, 0x20` is a classical frame, not leaf.
        let p = detect(&ctx(
            Some(("push", "rbp")),
            ("sub", "rsp, 0x20"),
            None,
            Abi::Win64,
        ));
        assert!(p.is_none());
    }

    #[test]
    fn does_not_misclassify_label_jmp_as_indirect_tail() {
        // Audit H7: `jmp loop` (label) used to match as
        // "Indirect tail-jump" because the loose register sniff
        // accepted any ≤4-char alphanumeric token.
        let p = detect(&ctx(None, ("jmp", "loop"), None, Abi::Win64));
        assert!(p.is_none(), "label target must not be tagged as register");
        let p2 = detect(&ctx(None, ("jmp", "1234"), None, Abi::Win64));
        assert!(
            p2.is_none(),
            "decimal target must not be tagged as register"
        );
    }

    #[test]
    fn detects_vtable_call() {
        let p = detect(&ctx(
            None,
            ("call", "qword ptr [rax+0x10]"),
            None,
            Abi::Win64,
        ))
        .unwrap();
        assert!(p.en.contains("vtable") || p.en.contains("Vtable"));
    }

    #[test]
    fn detects_vtable_slot0() {
        let p = detect(&ctx(None, ("call", "qword ptr [rcx]"), None, Abi::Win64)).unwrap();
        assert!(p.en.contains("slot-0"));
    }

    #[test]
    fn detects_seh_install_win32() {
        let p = detect(&ctx(
            None,
            ("mov", "dword ptr fs:[0], esp"),
            None,
            Abi::Cdecl,
        ))
        .unwrap();
        assert!(p.en.contains("SEH frame install"));
    }

    #[test]
    fn detects_security_cookie() {
        let p = detect(&ctx(
            None,
            ("mov", "rax, [__security_cookie]"),
            None,
            Abi::Win64,
        ))
        .unwrap();
        assert!(p.en.contains("/GS") || p.en.contains("canary"));
    }

    #[test]
    fn detects_atomic_cas() {
        let p1 = detect(&ctx(None, ("cmpxchg", "[rax], rdx"), None, Abi::Win64)).unwrap();
        assert!(p1.en.contains("compare-and-swap"));
        let p2 = detect(&ctx(
            None,
            ("lock", ""),
            Some(("cmpxchg", "[rax], rdx")),
            Abi::Win64,
        ))
        .unwrap();
        assert!(p2.en.contains("compare-and-swap"));
    }

    #[test]
    fn detects_cpuid() {
        let p = detect(&ctx(
            Some(("xor", "ecx, ecx")),
            ("cpuid", ""),
            None,
            Abi::Win64,
        ))
        .unwrap();
        assert!(p.en.contains("CPU-feature") || p.en.contains("vendor"));
    }

    #[test]
    fn detects_iat_thunk() {
        let p = detect(&ctx(
            None,
            ("jmp", "qword ptr [rip+0x1234]"),
            None,
            Abi::Win64,
        ))
        .unwrap();
        assert!(p.en.contains("IAT") || p.en.contains("GOT"));
    }

    #[test]
    fn detects_indirect_tail_jmp_register() {
        let p = detect(&ctx(None, ("jmp", "rax"), None, Abi::Win64)).unwrap();
        assert!(p.en.contains("Indirect tail-jump"));
    }

    #[test]
    fn no_match_for_normal_mov() {
        let p = detect(&ctx(None, ("mov", "rax, rbx"), None, Abi::Win64));
        assert!(p.is_none());
    }
}
