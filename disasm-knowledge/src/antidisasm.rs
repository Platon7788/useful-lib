//! Anti-disasm / anti-debug trick recogniser.
//!
//! Protectors and obfuscators (VMProtect, Themida, Obsidium, Enigma,
//! a long tail of indie packers) lay down sequences whose **whole
//! point** is to confuse the disassembler or detect a debugger. The
//! analyst can spot them by hand — but it takes time to learn the
//! shapes. This module makes the disasm tooltip do the spotting for
//! the analyst, with a one-line plain-language heads-up:
//!
//! * **Opaque predicate** — `mov reg, X; cmp reg, X; jne dead_branch` —
//!   the comparison's outcome is statically known but the disassembler
//!   has to follow both paths and the dead branch is junk.
//! * **Stack-based control flow** — `push target; ret` — bypasses
//!   CFG / ROP-style indirect dispatch.
//! * **Junk after unconditional jump** — `jmp X; <random byte>` —
//!   the byte right after a `jmp` is decoded into a phantom
//!   instruction by linear-sweep tools.
//! * **Self-modifying code marker** — `xor [rip+disp], reg` etc. —
//!   protector decryption stub writing back into the code stream.
//! * **Debugger probes** — `int 3` standalone, `int 2D`,
//!   `pushf; pop reg; test reg, 0x100` — see [`super::idiom`] /
//!   [`super::mnemonic`] for the simpler ones; this module catches
//!   the multi-step probes the idiom detector misses.
//! * **Anti-VM via CPUID** — `mov eax, 1; cpuid; bt ecx, 31` reads
//!   the hypervisor-present bit; `mov eax, 0x40000000; cpuid` reads
//!   the hypervisor vendor string.
//!
//! All recognisers are pure / no-alloc; they consume the same
//! prev/cur/next triple as the [`super::idiom`] and [`super::compiler`]
//! detectors and emit one [`AntiDisasmTrick`] on a hit.

use crate::i18n::Locale;

/// One recognised anti-disasm / anti-debug trick. Standard-tier
/// strings (`en`/`ru`) ship by default; Compact / Educational variants
/// fall back to Standard when not authored.
#[derive(Debug, Clone, Copy)]
pub struct AntiDisasmTrick {
    /// English Standard-tier description.
    pub en: &'static str,
    /// Russian Standard-tier description.
    pub ru: &'static str,
    /// Compact / Educational tier strings — empty by default.
    pub tiers: super::HintTiers,
}

impl AntiDisasmTrick {
    /// Locale-appropriate Standard-tier description. Stable shim
    /// for downstream callers.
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

/// Same shape as the other detectors' contexts — kept independent on
/// purpose so each module can evolve freely.
pub struct AntiDisasmContext<'a> {
    /// Previous instruction.
    pub prev: Option<(&'a str, &'a str)>,
    /// Current instruction.
    pub current: (&'a str, &'a str),
    /// Next instruction.
    pub next: Option<(&'a str, &'a str)>,
}

/// Run every recogniser. Returns the first match — recognisers are
/// ordered by specificity (most specific first).
#[must_use]
pub fn detect(ctx: &AntiDisasmContext<'_>) -> Option<AntiDisasmTrick> {
    let (mn, op) = ctx.current;

    // ── 1. Stack-based control flow: `push target; ret` ─────────────────
    //
    // The defining ROP/JOP gadget signature; legitimate code never
    // emits `push imm32; ret` deliberately. (`pop reg; ret` is
    // covered by the idiom detector — it's also a ROP signal but
    // shows up in normal epilogues, so we leave it there.)
    if eq(mn, "push")
        && let Some((next_m, _)) = ctx.next
        && (eq(next_m, "ret") || eq(next_m, "retn"))
        && is_immediate(op.trim())
    {
        return Some(TRICK_PUSH_RET_CFG);
    }

    // ── 2. Opaque predicate: `mov reg, X` then `cmp reg, X` ─────────────
    //
    // `mov reg, X` ... `cmp reg, X` ... `jne` — the test's outcome
    // is statically true, but the disassembler still walks the dead
    // path.
    //
    // The previous `cmp imm, imm` arm was removed (audit H4): x86 has
    // no encoding where the **destination** of `cmp` is an immediate
    // — the form `cmp <imm>, <imm>` was unreachable from any real
    // disassembler. The matching test fed the literal string
    // `"5, 5"`, which the parser accepted but no decoder ever emits.
    // Real opaque-predicate work is now done by the
    // `TRICK_OPAQUE_AFTER_MOV` arm below.
    if eq(mn, "cmp")
        && let Some((dst, src)) = split_two(op)
        && let Some((prev_m, prev_op)) = ctx.prev
        && eq(prev_m, "mov")
        && let Some((mov_dst, mov_src)) = split_two(prev_op)
        && eq(mov_dst, dst)
        && eq(mov_src, src)
    {
        return Some(TRICK_OPAQUE_AFTER_MOV);
    }

    // ── 3. Self-modifying code: write into RIP-relative or fixed code address ─
    if (eq(mn, "mov")
        || eq(mn, "xor")
        || eq(mn, "add")
        || eq(mn, "sub")
        || eq(mn, "or")
        || eq(mn, "and"))
        && let Some((dst, _)) = split_two(op)
        && dst.starts_with('[')
        && (dst.contains("rip") || dst.contains("eip"))
    {
        return Some(TRICK_SMC_RIP_WRITE);
    }

    // ── 4. Anti-VM via CPUID hypervisor-bit / vendor-leaf ───────────────
    //
    // The setup steps before `cpuid` are what give it away:
    // `mov eax, 1; cpuid` then `bt ecx, 31` — hypervisor-present.
    // `mov eax, 0x40000000; cpuid` — read hypervisor vendor.
    if eq(mn, "bt")
        && let Some((reg, bit)) = split_two(op)
        && (eq(reg, "ecx") || eq(reg, "rcx"))
        && (eq(bit, "31") || eq(bit, "0x1F") || eq(bit, "31d"))
        && let Some((prev_m, _)) = ctx.prev
        && eq(prev_m, "cpuid")
    {
        return Some(TRICK_HYPERVISOR_BIT);
    }
    if eq(mn, "cpuid")
        && let Some((prev_m, prev_op)) = ctx.prev
        && eq(prev_m, "mov")
        && let Some((dst, src)) = split_two(prev_op)
        && (eq(dst, "eax") || eq(dst, "rax"))
        && (src.contains("0x40000") || src.contains("40000000"))
    {
        return Some(TRICK_HYPERVISOR_VENDOR);
    }

    // ── 5. Trap-flag arming via popf / popfq ────────────────────────────
    //
    // `or [rsp/esp], 0x100; popf(q)` — the protector hands the
    // CPU a Trap Flag, the next instruction triggers a single-step
    // exception that the protector's own SEH handles to detect a
    // debugger. The immediate-match uses `is_trap_flag_imm` so
    // `0x1000` / `0x10000` substrings don't collide with `0x100`
    // (audit M8) — the previous `prev_op.contains("0x100")` arm
    // misclassified legitimate large bitmask `or`s.
    if (eq(mn, "popf") || eq(mn, "popfq") || eq(mn, "popfd"))
        && let Some((prev_m, prev_op)) = ctx.prev
        && eq(prev_m, "or")
        && (prev_op.contains("rsp") || prev_op.contains("esp"))
        && let Some((_, src)) = split_two(prev_op)
        && is_trap_flag_imm(src)
    {
        return Some(TRICK_TRAP_FLAG_ARM);
    }

    // ── 6. Anti-disasm "jump into instruction" — `jmp short $+2` ────────
    //
    // The destination address is two bytes ahead, which lands the
    // disassembler in the middle of what would have been the next
    // instruction. Common in mutation-engine output where the byte
    // after `jmp` is junk that real execution skips over.
    if eq(mn, "jmp") && (op.contains("$+2") || op.contains("+ 2") || op.ends_with("+2")) {
        return Some(TRICK_JMP_INTO_INSTRUCTION);
    }

    // ── 7. Anti-debug timing pair across a span (`rdtsc … rdtsc; sub`) ─
    //
    // Distinct from the `rdtsc; rdtsc` adjacent pair (which the
    // idiom detector already catches): if the **previous**
    // instruction is `rdtsc` and the current one is `sub` taking
    // the previous timestamp, the protector is measuring elapsed
    // cycles right now. We anchor on the `sub` step.
    if eq(mn, "sub")
        && let Some((prev_m, _)) = ctx.prev
        && eq(prev_m, "rdtsc")
    {
        return Some(TRICK_RDTSC_DELTA);
    }

    None
}

// ── Catalogue ────────────────────────────────────────────────────────────────

const TRICK_PUSH_RET_CFG: AntiDisasmTrick = AntiDisasmTrick {
    en: "Stack-based indirect jump (`push imm; ret`) — bypasses CFG / RFG analysis and breaks naive call-graph builders. Treat the immediate as the real jump target.",
    ru: "Косвенный переход через стек (`push imm; ret`) — обходит CFG / RFG-анализ и ломает наивные построители call-графа. Иммедиат — реальная цель перехода.",
    tiers: super::HintTiers {
        compact_en: "`push imm; ret` — CFG-bypassing indirect jump",
        compact_ru: "`push imm; ret` — косвенный переход в обход CFG",
        educational_en: "Placing a target address on the stack and executing `ret` redirects control identically to `jmp [target]` but without an explicit branch opcode, defeating tools that only follow `call`/`jmp`/`Jcc` edges to build a CFG. This technique underlies Return-Oriented Programming (ROP, formalised by Hovav Shacham, CCS 2007): a gadget chain is a sequence of `push addr; ret` or register-load-then-`ret` pairs that string arbitrary computations together. In a protector context (VMProtect, Themida dispatcher stubs) the immediate is typically an encrypted handler address that the protector decrypts at run time before pushing; static analysis sees a constant but the constant changes per run or per build. To follow the flow, note the immediate pushed, resolve it as an address in the binary's memory layout, and treat the `ret` as an unconditional jump to that address.",
        educational_ru: "Размещение целевого адреса на стеке и выполнение `ret` перенаправляет управление так же, как `jmp [target]`, но без явного опкода ветвления, обманывая инструменты, строящие CFG только по рёбрам `call`/`jmp`/`Jcc`. Эта техника лежит в основе Return-Oriented Programming (ROP, формализован Ховавом Шахамом, CCS 2007): gadget-цепочка — это последовательность пар `push addr; ret` или загрузка-в-регистр-затем-`ret`, объединяющих произвольные вычисления. В контексте протектора (VMProtect, диспетчерские стабы Themida) иммедиат — как правило, зашифрованный адрес обработчика, который протектор расшифровывает во время выполнения перед push; статический анализ видит константу, но она меняется от запуска к запуску или от сборки к сборке. Чтобы продолжить трассировку, запомните помещённый иммедиат, разрешите его как адрес в памяти бинарника и трактуйте `ret` как безусловный переход к этому адресу.",
    },
};

const TRICK_OPAQUE_AFTER_MOV: AntiDisasmTrick = AntiDisasmTrick {
    en: "Opaque predicate: a `mov reg, X` immediately followed by `cmp reg, X` — the comparison is rigged to a known result, so the next Jcc has a predetermined branch.",
    ru: "Opaque predicate: `mov reg, X` сразу за которым `cmp reg, X` — сравнение подтасовано к известному результату, следующий Jcc предсказуем.",
    tiers: super::HintTiers {
        compact_en: "Opaque predicate: `mov reg, X; cmp reg, X`",
        compact_ru: "Opaque predicate: `mov reg, X; cmp reg, X`",
        educational_en: "An opaque predicate is a Boolean expression whose value is statically determined but appears non-trivial to an automated analyser. The canonical form `mov reg, X; cmp reg, X` makes the \"equal\" flag deterministically set (the value in `reg` was just loaded from the same constant `X`), so the following `je` always jumps and the following `jne` never jumps. Protectors (e.g. Themida, Code Virtualizer, Obsidium) scatter these throughout the control flow to force disassemblers to model dead branches; the dead path typically contains junk bytes or a deliberately invalid instruction sequence that crashes naive emulators. The analyst's counter-move is to evaluate the predicate at the `mov` site (the outcome is known: ZF=1 after the `cmp`) and mark the untaken branch as dead code, collapsing the fork to a single-edge unconditional flow. In symbolic execution, opaque predicates saturate the path-condition solver with trivially satisfiable constraints, inflating analysis time.",
        educational_ru: "Opaque predicate — булевское выражение, значение которого статически определено, но кажется нетривиальным для автоматического анализатора. Каноническая форма `mov reg, X; cmp reg, X` детерминированно устанавливает флаг \"равно\" (значение в `reg` только что загружено из той же константы `X`), поэтому следующий `je` всегда прыгает, а `jne` — никогда. Протекторы (Themida, Code Virtualizer, Obsidium) рассыпают их по всему потоку управления, заставляя дизассемблеры моделировать мёртвые ветви; мёртвая ветвь обычно содержит мусорные байты или намеренно некорректную последовательность инструкций, которая крашит наивные эмуляторы. Контрмера аналитика: вычислить предикат в точке `mov` (результат известен: ZF=1 после `cmp`) и пометить непройденную ветвь как мёртвый код, свернув развилку до однорёберного безусловного потока. При символьном выполнении opaque-предикаты перегружают решатель условий пути тривиально выполнимыми ограничениями, раздувая время анализа.",
    },
};

const TRICK_SMC_RIP_WRITE: AntiDisasmTrick = AntiDisasmTrick {
    en: "Self-modifying code marker: a write into `[rip+disp]` (or `[eip+disp]`) — the protector is patching code in place. Decryption stubs and runtime polymorphism look like this.",
    ru: "Маркер самомодификации: запись в `[rip+disp]` (или `[eip+disp]`) — протектор патчит код на лету. Так выглядят декрипт-стабы и runtime-полиморфизм.",
    tiers: super::HintTiers {
        compact_en: "Self-modifying RIP-relative write to code",
        compact_ru: "Самомодификация: RIP-relative запись в код",
        educational_en: "Writing through `[rip+disp]` targets memory relative to the current instruction pointer, which in a flat-layout binary maps directly into the code section. Protector decryption stubs (VMProtect loader, Themida unpacking layer, Enigma protector) use exactly this pattern: they `xor`, `add`, or `mov` bytes into the code stream to decrypt the next handler before transferring control. On modern OSes, the code section is mapped read-execute, so a successful write here implies either the protector called `VirtualProtect`/`mprotect` to make it writable (watch for that call earlier in the trace), or the binary loaded into a RWX mapping (a red flag for evasion). The static disassembly you see is therefore the encrypted / uninitialised form; the real opcodes only exist at run time. To analyse the real code, use a debugger with a hardware breakpoint on the destination address, let the decryption run, then dump the decrypted section.",
        educational_ru: "Запись через `[rip+disp]` адресует память относительно текущего указателя инструкций, что в бинарнике с плоской компоновкой напрямую отображается в секцию кода. Именно такой паттерн используют декрипт-стабы протекторов (загрузчик VMProtect, слой распаковки Themida, протектор Enigma): они `xor`'ят, `add`'ят или `mov`'ят байты в поток кода, расшифровывая следующий обработчик перед передачей управления. На современных ОС секция кода отображается как read-execute, поэтому успешная запись сюда означает либо что протектор вызвал `VirtualProtect`/`mprotect` для включения записи (следите за этим вызовом раньше в трассе), либо что бинарник загружен в RWX-маппинг (тревожный сигнал об уклонении). Статический дизассемблированный код, который вы видите, — это зашифрованная/неинициализированная форма; реальные опкоды существуют только в рантайме. Для анализа реального кода поставьте аппаратную точку останова на адрес-назначение, дайте расшифровке выполниться, затем сдампьте расшифрованную секцию.",
    },
};

const TRICK_HYPERVISOR_BIT: AntiDisasmTrick = AntiDisasmTrick {
    en: "Anti-VM check: `bt ecx, 31` after `cpuid` reads bit 31 of CPUID leaf 1 ECX — the \"hypervisor present\" flag. Set ⇒ running inside a VM, protector typically refuses to continue.",
    ru: "Анти-VM проверка: `bt ecx, 31` после `cpuid` читает бит 31 ECX листа 1 — флаг \"hypervisor present\". Установлен ⇒ виртуалка, протектор обычно отказывается работать.",
    tiers: super::HintTiers {
        compact_en: "Anti-VM: CPUID leaf 1 `ecx` bit 31 (hypervisor present)",
        compact_ru: "Анти-VM: CPUID лист 1 `ecx` бит 31 (hypervisor present)",
        educational_en: "CPUID leaf 1 returns processor feature flags in EAX/EBX/ECX/EDX. Bit 31 of ECX is architecturally reserved as the \"Hypervisor Present\" bit: any compliant hypervisor sets it when virtualising the CPUID instruction (Intel SDM Vol. 2A, CPUID; AMD APM Vol. 3, CPUID). `bt ecx, 31` tests that bit and sets CF; the following `jc` (or `jb`, `jnc`, `jnb`) is the anti-VM branch. Protectors (VMProtect, Themida, Enigma, custom packers) use this to abort execution or switch to a crippled mode when they detect virtualisation — analysis sandboxes (VMware, VirtualBox, QEMU/KVM, Hyper-V) all set the hypervisor bit. The analyst's option is to patch CF after the `cpuid` (clear it so the branch falls through to the normal path), or use a hardware-level hypervisor that hides the bit (Intel VMCS CPUID intercept with ECX.31 cleared in the result). A complementary check follows at leaf `0x40000000` to read the vendor string (see `TRICK_HYPERVISOR_VENDOR`).",
        educational_ru: "CPUID лист 1 возвращает флаги возможностей процессора в EAX/EBX/ECX/EDX. Бит 31 ECX архитектурно зарезервирован как флаг \"Hypervisor Present\": любой корректный гипервизор устанавливает его при виртуализации инструкции CPUID (Intel SDM Vol. 2A, CPUID; AMD APM Vol. 3, CPUID). `bt ecx, 31` проверяет этот бит и устанавливает CF; следующий `jc` (или `jb`, `jnc`, `jnb`) — ветвь анти-VM. Протекторы (VMProtect, Themida, Enigma, кастомные пакеры) используют это для прерывания выполнения или переключения в урезанный режим при обнаружении виртуализации — анализируемые sandbox-среды (VMware, VirtualBox, QEMU/KVM, Hyper-V) устанавливают hypervisor-бит. Контрмера аналитика: пропатчить CF после `cpuid` (сбросить, чтобы ветвь прошла по нормальному пути) или использовать гипервизор уровня железа, скрывающий бит (Intel VMCS CPUID intercept с очищенным ECX.31 в результате). Дополнительная проверка следует через лист `0x40000000` для чтения vendor-строки (см. `TRICK_HYPERVISOR_VENDOR`).",
    },
};

const TRICK_HYPERVISOR_VENDOR: AntiDisasmTrick = AntiDisasmTrick {
    en: "Anti-VM check: `cpuid` with EAX=0x40000000 returns the hypervisor vendor string in EBX/ECX/EDX (\"VMwareVMware\", \"KVMKVMKVM\", \"Microsoft Hv\", …). Compared against a blacklist to refuse analysis VMs.",
    ru: "Анти-VM проверка: `cpuid` с EAX=0x40000000 возвращает vendor-строку гипервизора в EBX/ECX/EDX (\"VMwareVMware\", \"KVMKVMKVM\", \"Microsoft Hv\", …). Сравнивается с blacklist'ом, чтобы отказать в analysis-VM.",
    tiers: super::HintTiers {
        compact_en: "Anti-VM: CPUID `0x40000000` hypervisor vendor string",
        compact_ru: "Анти-VM: CPUID `0x40000000` vendor-строка гипервизора",
        educational_en: "The CPUID \"hypervisor leaf\" range `0x40000000`-`0x400000FF` is a de-facto standard (not in the original Intel SDM, later acknowledged in Vol. 2A footnotes) where hypervisors expose an identity string and feature flags. Leaf `0x40000000` returns the maximum hypervisor leaf in EAX and a 12-byte ASCII vendor string packed into EBX, ECX, EDX: VMware returns `\"VMwareVMware\"`, KVM returns `\"KVMKVMKVM\"`, Hyper-V returns `\"Microsoft Hv\"`, Xen returns `\"XenVMMXenVMM\"`, VirtualBox returns `\"VBoxVBoxVBox\"`. Protectors load `eax, 0x40000000`, execute `cpuid`, then compare `ebx`/`ecx`/`edx` against a hardcoded blacklist; a match triggers evasion or termination. The counter-measure is to intercept CPUID at the hypervisor level and return zero or a custom non-blacklisted vendor string. Alternatively, a debugger script can NOP the comparison branch. After the `cpuid` at leaf `0x40000000`, look for a sequence of `cmp ebx, <imm32>; je <abort>` to find the exact blacklist the protector uses.",
        educational_ru: "Диапазон «hypervisor leaf» CPUID `0x40000000`-`0x400000FF` — де-факто стандарт (изначально не был в Intel SDM, позднее отражён в сносках Vol. 2A), где гипервизоры раскрывают строку идентификации и флаги возможностей. Лист `0x40000000` возвращает максимальный hypervisor leaf в EAX и 12-байтную ASCII vendor-строку, упакованную в EBX, ECX, EDX: VMware возвращает `\"VMwareVMware\"`, KVM — `\"KVMKVMKVM\"`, Hyper-V — `\"Microsoft Hv\"`, Xen — `\"XenVMMXenVMM\"`, VirtualBox — `\"VBoxVBoxVBox\"`. Протекторы загружают `eax, 0x40000000`, выполняют `cpuid`, затем сравнивают `ebx`/`ecx`/`edx` с захардкоженным blacklist'ом; совпадение запускает уклонение или завершение. Контрмера: перехватить CPUID на уровне гипервизора и вернуть ноль или кастомную vendor-строку, не входящую в blacklist. Как вариант, скрипт отладчика может NOP'нуть ветвь сравнения. После `cpuid` на листе `0x40000000` ищите последовательность `cmp ebx, <imm32>; je <abort>` для обнаружения точного blacklist'а, которым пользуется протектор.",
    },
};

const TRICK_TRAP_FLAG_ARM: AntiDisasmTrick = AntiDisasmTrick {
    en: "Anti-debug: `or [rsp], 0x100; popf` arms the Trap Flag manually — the next instruction raises a single-step exception that the protector's own SEH catches. If a debugger swallows the exception instead, the protector knows it's being analysed.",
    ru: "Анти-debug: `or [rsp], 0x100; popf` вручную выставляет Trap Flag — следующая инструкция вызовет single-step исключение, которое перехватит SEH протектора. Если отладчик перехватит — протектор поймёт что его анализируют.",
    tiers: super::HintTiers {
        compact_en: "Anti-debug: `or [rsp], 0x100; popf` arms Trap Flag",
        compact_ru: "Анти-debug: `or [rsp], 0x100; popf` взводит Trap Flag",
        educational_en: "The x86 EFLAGS Trap Flag (TF, bit 8 = `0x100`) causes the CPU to raise a `STATUS_SINGLE_STEP` (`EXCEPTION_SINGLE_STEP`, `0x80000004`) exception after each instruction. Protectors arm it by OR-ing the flags image sitting on top of `rsp` (the `pushf`-saved copy) and then restoring it with `popf` (or `popfq`/`popfd`). The SEH chain installed by the protector's initialisation code catches the resulting single-step exception and uses it as a self-modifying decryption clock or integrity signal. When a debugger is attached, its exception handler intercepts the single-step first (since it has the highest priority in the exception dispatch chain); if the protector's handler never fires, the protector's state machine stalls or detects the anomaly. To bypass: either set TF=0 in the flags register after the `popf` executes (before the next instruction), or install a low-level `EXCEPTION_CONTINUE_EXECUTION` handler that clears TF and lets the protector's handler see the exception as if no debugger were present (the \"pass exception to debuggee\" option in OllyDbg / x64dbg).",
        educational_ru: "Флаг Trap Flag процессора x86 (TF, бит 8 = `0x100`) заставляет CPU генерировать исключение `STATUS_SINGLE_STEP` (`EXCEPTION_SINGLE_STEP`, `0x80000004`) после каждой инструкции. Протекторы взводят его, применяя OR к образу флагов на вершине `rsp` (сохранённой копии от `pushf`) и восстанавливая его через `popf` (или `popfq`/`popfd`). Цепочка SEH, установленная инициализирующим кодом протектора, перехватывает возникающее single-step исключение и использует его как тактовый сигнал расшифровки самомодификации или сигнал целостности. При подключённом отладчике его обработчик исключений перехватывает single-step первым (поскольку имеет наивысший приоритет в цепочке диспетчеризации исключений); если обработчик протектора не срабатывает, его конечный автомат зависает или обнаруживает аномалию. Обход: либо сбросить TF=0 в регистре флагов после выполнения `popf` (до следующей инструкции), либо установить низкоуровневый обработчик `EXCEPTION_CONTINUE_EXECUTION`, сбрасывающий TF и позволяющий обработчику протектора видеть исключение, как будто отладчика нет (опция \"передать исключение отлаживаемому\" в OllyDbg / x64dbg).",
    },
};

const TRICK_JMP_INTO_INSTRUCTION: AntiDisasmTrick = AntiDisasmTrick {
    en: "Anti-disasm: `jmp short $+2` jumps into the byte right after itself, derailing linear-sweep disassemblers. The byte the jump lands on is the real first byte of the next instruction; the byte immediately after `jmp` is junk to confuse static analysis.",
    ru: "Анти-disasm: `jmp short $+2` перепрыгивает в байт сразу после себя, ломая линейный sweep-дизассемблер. Байт, в который попадает прыжок, — реальное начало следующей инструкции; байт сразу после `jmp` — мусор для путаницы статического анализа.",
    tiers: super::HintTiers {
        compact_en: "Anti-disasm: `jmp short $+2` into next byte",
        compact_ru: "Анти-disasm: `jmp short $+2` в следующий байт",
        educational_en: "`jmp short $+2` encodes as `EB 00` — a two-byte short jump with a zero displacement, landing on the byte immediately following the opcode (at `$+2`). Linear-sweep disassemblers decode the junk byte at `$+2` as the start of an instruction, producing a phantom instruction that overlaps the real code. Recursive-descent / CFG-aware disassemblers follow only the taken edge (`$+2`) and never decode the junk byte as an instruction start. The technique appears in OpenSecurityTraining's anti-RE materials and is a staple of mutation engines (e.g. NGVCK, older AVP morphers) that inject it as a cheap confuser. A variant uses `jmp short $+N` where `N > 2` and the skipped bytes are a prefix byte (`0xF3`, `0xF2`, `0x66`) that would be silently consumed by the following opcode, changing its interpretation for the linear tool without affecting the real execution path. The fix for static analysis is to mark the skipped byte(s) as data and force-disassemble from `$+2`.",
        educational_ru: "`jmp short $+2` кодируется как `EB 00` — двухбайтный короткий переход с нулевым смещением, приземляющийся на байт сразу за опкодом (на `$+2`). Линейный sweep-дизассемблер декодирует мусорный байт по `$+2` как начало инструкции, порождая фантомную инструкцию, перекрывающую реальный код. Рекурсивный спуск / CFG-aware дизассемблер следует только по взятому ребру (`$+2`) и никогда не декодирует мусорный байт как начало инструкции. Техника описана в материалах OpenSecurityTraining по анти-RE и является стандартным элементом mutation-движков (NGVCK, старые AVP-морферы), внедряющих её как дешёвый конфузер. Вариант использует `jmp short $+N` при `N > 2`, где пропущенные байты — байты префикса (`0xF3`, `0xF2`, `0x66`), которые молча потребляет следующий опкод, меняя его интерпретацию для линейного инструмента, не влияя на реальный путь выполнения. Исправление для статического анализа: пометить пропущенный(е) байт(ы) как данные и принудительно дизассемблировать с `$+2`.",
    },
};

const TRICK_RDTSC_DELTA: AntiDisasmTrick = AntiDisasmTrick {
    en: "Anti-debug timing measurement: the previous `rdtsc` reading is being subtracted right here — a debugger's single-step / interrupt overhead inflates the delta, exposing analysis. Pair this with an earlier `rdtsc; mov [...], edx:eax`.",
    ru: "Анти-debug замер времени: разница со счётчиком тактов от прошлого `rdtsc` вычисляется прямо здесь — single-step / прерывания отладчика раздувают её, выдавая анализ. Парная инструкция — более ранний `rdtsc; mov [...], edx:eax`.",
    tiers: super::HintTiers {
        compact_en: "Anti-debug: `rdtsc` delta timing check",
        compact_ru: "Анти-debug: проверка разницы тактов `rdtsc`",
        educational_en: "`rdtsc` reads the processor's Time Stamp Counter (TSC) into `edx:eax`; a second `rdtsc` followed by `sub` computes the elapsed cycle count between the two reads. Under normal execution the delta for a short code region is a few hundred to a few thousand cycles. Under a debugger, each single-step or software breakpoint trap inflates the delta by tens of thousands to millions of cycles (the OS interrupt handler, the debugger's event dispatch, and the breakpoint callback all consume time). The protector sets a threshold (say, 10 000 cycles); exceeding it triggers an evasion branch or integrity failure. Countermeasures include: (1) patching the comparison to always branch \"clean\" (NOP or change the conditional), (2) using a hypervisor that virtualises RDTSC and returns fabricated monotonically small deltas, (3) setting a hardware breakpoint after the second `rdtsc` and modifying `eax`/`edx` to a plausible low value before the `sub` executes. Note that on multi-core systems TSC may not be synchronised across cores (Intel TSC invariant bit, CPUID leaf `0x80000007` EDX bit 8 on AMD); a context switch between the two reads can produce a spurious large delta even without a debugger.",
        educational_ru: "`rdtsc` считывает счётчик тактов процессора (TSC) в `edx:eax`; второй `rdtsc`, за которым следует `sub`, вычисляет количество тактов, прошедших между двумя чтениями. При нормальном выполнении дельта для небольшой области кода составляет несколько сотен — несколько тысяч тактов. Под отладчиком каждый single-step или программная точка останова раздувает её до десятков тысяч — миллионов тактов (обработчик прерывания ОС, диспетчеризация событий отладчика и callback точки останова — всё потребляет время). Протектор устанавливает порог (например, 10 000 тактов); превышение запускает ветвь уклонения или отказ целостности. Контрмеры: (1) пропатчить сравнение так, чтобы всегда ветвиться по «чистому» пути (NOP или изменить условный переход), (2) использовать гипервизор, виртуализирующий RDTSC и возвращающий синтетически малые монотонные дельты, (3) установить аппаратную точку останова после второго `rdtsc` и подправить `eax`/`edx` до правдоподобно малого значения перед выполнением `sub`. Замечание: на многоядерных системах TSC может не быть синхронизирован между ядрами (бит инвариантности Intel TSC, CPUID лист `0x80000007` EDX бит 8 на AMD); переключение контекста между двумя чтениями может дать ложно большую дельту даже без отладчика.",
    },
};

// ── Helpers ──────────────────────────────────────────────────────────────────

#[inline]
fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[inline]
fn split_two(operands: &str) -> Option<(&str, &str)> {
    let (a, b) = operands.split_once(',')?;
    Some((a.trim(), b.trim()))
}

fn is_immediate(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with("0x") || t.starts_with("0X") {
        return t[2..].chars().all(|c| c.is_ascii_hexdigit() || c == '_');
    }
    let head = t.as_bytes()[0];
    head.is_ascii_digit() || head == b'-' || head == b'+'
}

/// Exact-match for the immediate "Trap Flag bit (0x100 / 256)" — the
/// only value that arms the TF via `popf`. We compare the parsed
/// numeric value, not a substring, so `0x1000` etc. don't false-fire.
fn is_trap_flag_imm(s: &str) -> bool {
    let t = s.trim();
    if t == "256" {
        return true;
    }
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X"))
        && let Ok(v) = u64::from_str_radix(hex.trim_end_matches('_'), 16)
    {
        return v == 0x100;
    }
    if let Some(hex) = t.strip_suffix('h').or_else(|| t.strip_suffix('H'))
        && let Ok(v) = u64::from_str_radix(hex, 16)
    {
        return v == 0x100;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(
        prev: Option<(&'a str, &'a str)>,
        cur: (&'a str, &'a str),
        next: Option<(&'a str, &'a str)>,
    ) -> AntiDisasmContext<'a> {
        AntiDisasmContext {
            prev,
            current: cur,
            next,
        }
    }

    #[test]
    fn detects_push_ret_indirect() {
        let t = detect(&ctx(None, ("push", "0x401000"), Some(("ret", "")))).unwrap();
        assert!(t.en.contains("Stack-based"));
    }

    #[test]
    fn ignores_push_reg_ret_for_this_module() {
        // `push reg; ret` is the more general ROP gadget — the
        // idiom detector handles it. We only flag `push imm; ret`.
        let t = detect(&ctx(None, ("push", "rax"), Some(("ret", ""))));
        assert!(t.is_none());
    }

    #[test]
    fn does_not_misfire_on_constant_pair_cmp() {
        // `cmp <imm>, <imm>` has no x86 encoding — destination of
        // `cmp` is always r/m. The previous arm in this module
        // fired on that synthetic shape; the test now pins that
        // the form is correctly **ignored**. Real opaque predicates
        // are caught by `TRICK_OPAQUE_AFTER_MOV` (see test below).
        let t = detect(&ctx(None, ("cmp", "5, 5"), Some(("jne", "0x401000"))));
        assert!(t.is_none());
    }

    #[test]
    fn detects_opaque_after_mov() {
        let t = detect(&ctx(
            Some(("mov", "eax, 5")),
            ("cmp", "eax, 5"),
            Some(("jne", "0x401000")),
        ))
        .unwrap();
        assert!(t.en.contains("Opaque predicate"));
    }

    #[test]
    fn detects_smc_rip_write() {
        let t = detect(&ctx(None, ("xor", "[rip+0x100], eax"), None)).unwrap();
        assert!(t.en.contains("Self-modifying"));
    }

    #[test]
    fn detects_hypervisor_bit() {
        let t = detect(&ctx(Some(("cpuid", "")), ("bt", "ecx, 31"), None)).unwrap();
        assert!(t.en.contains("Anti-VM"));
        assert!(t.en.contains("hypervisor"));
    }

    #[test]
    fn detects_hypervisor_vendor() {
        let t = detect(&ctx(Some(("mov", "eax, 0x40000000")), ("cpuid", ""), None)).unwrap();
        assert!(t.en.contains("vendor"));
    }

    #[test]
    fn detects_trap_flag_arming() {
        let t = detect(&ctx(Some(("or", "[rsp], 0x100")), ("popf", ""), None)).unwrap();
        assert!(
            t.en.contains("Trap Flag")
                || t.en.contains("anti-debug")
                || t.en.contains("Anti-debug")
        );
    }

    #[test]
    fn detects_jmp_into_next_byte() {
        let t = detect(&ctx(None, ("jmp", "short $+2"), None)).unwrap();
        assert!(t.en.contains("Anti-disasm"));
    }

    #[test]
    fn detects_rdtsc_delta() {
        let t = detect(&ctx(Some(("rdtsc", "")), ("sub", "eax, [rsp+8]"), None)).unwrap();
        assert!(t.en.contains("timing"));
    }

    #[test]
    fn no_match_for_normal_code() {
        let t = detect(&ctx(None, ("mov", "rax, rbx"), None));
        assert!(t.is_none());
    }
}
