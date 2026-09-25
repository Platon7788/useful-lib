# prof — спецификация и дорожная карта

> **Статус и следующий шаг — [`NEXT.md`](NEXT.md).**

Статус: целевая спецификация (target). Документ задаёт, куда идёт код. §3
(формат потока) нормативен с Фазы 1. Итоги фаз и оставшиеся расхождения — §14.

Цель одним предложением: профайлер для Rust-программ, который целиком заменяет
puffin и Tracy — потоки, нагрузка, кадры и фризы, накладные расходы, память,
блокировки, «гигиена» — с одним форматом потока для панели в процессе,
отдельного viewer-а через shared memory и файлов захвата.

---

## 1. Цели, не-цели, планки качества

### 1.1 Что берём у конкурентов

| Возможность | puffin | Tracy | prof (цель) |
|---|---|---|---|
| Зоны: имя, файл/строка, динамический текст | да (`data`) | да (name/text/color/value) | да + цвет + число + callstack |
| Кадры | один поток кадров | именованные наборы, разрывные кадры, картинки кадров | именованные наборы, разрывные, бюджет, картинки (поздно) |
| Flamegraph / merged | да | да (flame + статистика) | да, top-down и bottom-up |
| Графики (plots) | нет | number/memory/percentage, step/fill | да + duration, типы значений |
| Сообщения | нет | цвет, callstack | цвет, уровень, callstack, связь с `tracing` |
| Память | нет | именованные пулы, callstack, утечки, фрагментация | `prof-alloc`: всё из Tracy + дельта по зонам + churn |
| Блокировки | нет | Lockable-обёртки, contention | обёртки `Mutex`/`RwLock`/`Condvar` + анализ |
| GPU-зоны | нет | Vulkan/D3D/GL/CUDA | зарезервировано в формате, реализация позже |
| Семплинг, context switch, CPU usage | нет | ETW/perf, топология ядер | `prof-sys`: ETW сначала |
| Статистика, find zone, гистограммы, сравнение захватов | базовая | полная | полная + insights + CI |
| Source view, аннотации, app info, параметры | нет | да | да |
| Удалённый просмотр | `puffin_http` (TCP) | TCP, on-demand | shared memory (xshm), on-demand |
| Файл захвата | да | да | да, поток + индекс-футер |
| Накладные расходы | ~50–100 нс/scope | ~2–5 нс/зона (rdtsc + lock-free очередь) | ≤ 20 нс/пара с TSC |

Идеи из современных Rust-инструментов: `hotpath` (атрибут на функцию, отчёт
в конце процесса, alloc-замеры на функцию — берём `#[profile]` и CLI-отчёт),
`superluminal-perf` (минимальный API begin/end с цветом — берём цвет на
callsite), `tracing-tracy` (Layer, fibers для async — берём модель async-лейнов).

### 1.2 Цели

1. Один бинарный поток событий. Панель в процессе, viewer через shm, файл,
   CLI и экспорт читают одно и то же.
2. Запись без гонок данных и без паники на горячем пути. Потери либо нулевые,
   либо посчитаны и видны (записи `Gap`/`DropReport`).
3. Ограниченная память на стороне программы. Пользователь задаёт бюджет,
   профайлер его не превышает.
4. Анализ как библиотека: статистика, фризы, insights доступны без UI
   (CI, CLI, тесты).
5. Базовые крейты — `unsafe_code = "forbid"`. Весь `unsafe` уходит в
   `prof-alloc` и `prof-sys`, в каждом блоке `// SAFETY:`.

### 1.3 Не-цели

- Импорт файлов puffin, вывод в сервер Tracy.
- Сетевой транспорт в v1 (только shm на Windows и файлы). См. открытые вопросы.
- Инструментирование чужих процессов без их согласия (инъекция, хуки).
- Замена полноценного семплирующего профайлера (VTune, Superluminal).
  `prof-sys` даёт семплинг «достаточно хороший» для связки с зонами.

### 1.4 Планки качества (x86-64, современный десктопный CPU, release)

| Метрика | Цель | Как меряем |
|---|---|---|
| Выключено во время компиляции (`enabled` off) | 0 инструкций | `cargo asm` на примере, тест размера |
| Выключено в рантайме | 1 relaxed load + ветка, без чтения часов | divan-бенч, ≤ 1 нс |
| Зона begin+end, TSC-часы | ≤ 20 нс (цель 12) | divan, CI-порог 25 нс |
| Зона begin+end, `Instant`/QPC | ≤ 60 нс | divan |
| Зона с текстом ≤ 32 байт | ≤ 45 нс | divan |
| Plot / frame mark | ≤ 15 нс | divan |
| Память на поток по умолчанию | 256 КиБ кольца + TLS | тест учёта |
| Глобальный бюджет по умолчанию | 64 МиБ (кольца + backlog) | тест + insight при превышении |
| Потери | счётчик на поток, запись `Gap` в поток | property-тест |
| Горячий путь | без аллокаций, без блокировок, без `panic!`/`unwrap` | clippy `unwrap_used`/`expect_used` deny в `record` |
| Viewer | 60 fps на захвате в 10 млн зон; открытие файла 10 млн зон ≤ 2 с | headless-бенч |

---

## 2. Крейты

```
useful-lib/                      (headless, без UI)
  prof-core          forbid unsafe  запись, формат, модель, анализ, insights, экспорт
  prof-core-macros   forbid unsafe  proc-macro #[profile]
  prof-tracing       forbid unsafe  tracing_subscriber::Layer
  prof-shm           forbid unsafe  транспорт поверх xshm (cfg(windows))
  prof-symbols       forbid unsafe  символизация адресов (PDB/DWARF), offline
  prof-cli           forbid unsafe  бинарь `prof`: check / stats / export / diff
  prof-alloc         unsafe        GlobalAlloc-обёртка
  prof-sys           unsafe        ETW (Windows), позже perf_event (Linux)
egui-custom-mods/                (workspace forbid unsafe)
  egui-prof                         панель для egui
  prof-viewer                       отдельное приложение (eframe), publish = false
../xshm                          (unsafe внутри, наружу безопасный API)
```

Граф зависимостей (стрелка — «зависит от»):

```
prof-core-macros ──(реэкспорт)── prof-core
prof-tracing ─► prof-core, tracing, tracing-subscriber
prof-alloc   ─► prof-core
prof-sys     ─► prof-core, windows-sys (или ferrisetw, см. вопросы)
prof-shm     ─► prof-core, xshm
prof-symbols ─► prof-core (типы модулей/стеков), pdb, object, addr2line
prof-cli     ─► prof-core, prof-symbols
egui-prof    ─► prof-core, egui/epaint/emath, egui-mods-core, egui-vtable,
                egui-vtree, egui-tabs, egui-window, egui-modal,
                (feature "graph") egui-graph, (feature "listing") egui-listing,
                (feature "hex") egui-hex, (feature "shm") prof-shm
prof-viewer  ─► egui-prof (все фичи), prof-shm, prof-symbols, eframe,
                egui-theme-kit (packs, widgets, chrome)
```

Фичи `prof-core`:

| Фича | По умолчанию | Смысл |
|---|---|---|
| `enabled` | да | Выключена — все макросы разворачиваются в `()`/пустой guard, типы остаются (код компилируется) |
| `macros` | да | реэкспорт `#[profile]` |
| `tsc` | да | часы через `quanta` (rdtsc с калибровкой) при инвариантном TSC, иначе `Instant` |
| `callstack` | нет | захват стеков через крейт `backtrace` (безопасный API) — план |
| `compress` | да | `lz4_flex` (режим safe) для файлов (shm-блоки — Фаза 4) |
| `serde` | нет | serde для `Budgets`, `Insight`, отчётов — план |
| `chrome` | да | экспорт Chrome/Perfetto JSON |
| `perfetto` | нет | экспорт Perfetto protobuf (поздняя фаза) |

Правило: `prof-core` не зависит ни от egui, ни от xshm, ни от ОС-специфичного
`unsafe`. Расширения (`prof-alloc`, `prof-sys`) пишут в тот же поток через
публичный API расширений `prof_core::ext` (регистрация своих kind-ов, запись
сырых записей в кольцо текущего потока или в системный поток).

---

## 3. Модель данных и формат потока

Раздел **нормативный** (с Фазы 1): так пишет и читает `prof_core::format`,
эталон — golden-файлы `prof-core/tests/golden/v1_*.prof` и их дампы
`format::dump` (`*.txt`). Потоки Фазы 0 (другое кадрирование) не читаются —
они не выпускались.

### 3.1 Принципы

- Поток = заголовок + последовательность **кадров**; кадр несёт один блок,
  сжатый сегмент блоков или индекс файла. Блок самодостаточен: дельты
  времени сбрасываются в начале блока, блок декодируется без соседей.
  Потеря блока не ломает остальные.
- Блок ≤ 60 КиБ (помещается в одно сообщение xshm, лимит 65 535 байт).
  Транспорт (Фаза 4) передаёт блоки без кадров.
- Запись внутри блока: `kind: u8`, `len: varint`, `payload[len]`.
  Неизвестный `kind` пропускается по `len`. Лишние байты в конце payload
  игнорируются — так добавляются поля без смены major-версии
  (необязательные поля помечены `[...]`, они всегда в конце).
- Числа — LEB128 varint; знаковые — zigzag. Фиксированные поля — little
  endian (`u32 LE`, `u64 LE`, `f64 LE` = биты IEEE-754). Строки — varint
  длины + UTF-8 (читатель берёт валидный префикс).
- Время — сырые тики часов (`u64`). Запись «со временем» несёт первым
  полем `dt` — zigzag-дельту от предыдущей записи со временем в том же
  блоке (первая — от `base_tick`; TSC между ядрами теоретически может идти
  назад). Записи без `dt` цепочку не двигают.
- Цвет — `u32 LE`: `0` — нет цвета, иначе `0xAARRGGBB` (писатель ставит
  `AA = 0xFF`, читатель берёт `RRGGBB`).
- Идентификаторы (callsite, string, thread, plot, lock, pool, callstack)
  — `u32`, уникальны в пределах потока одного процесса; callsite-ы
  плотные, с 1 (0 — «нет»). Графики и наборы кадров используют id своего
  колсайта. Viewer с несколькими процессами держит пространство имён на
  процесс.

### 3.2 Заголовок потока

```
magic      = b"PROFSTRM"             8 байт
major: u16 LE = 1, minor: u16 LE = 0 несовместимость = смена major
header_len: u32 LE, затем header_len байт TLV-полей:
  поле = tag varint, len varint, value[len]; неизвестный tag пропускается
```

| tag | Поле | value |
|---|---|---|
| 1 | pid | varint |
| 2 | exe_path | UTF-8 |
| 3 | app_name | UTF-8 |
| 4 | start_wall_utc_ns | u64 LE, нс от UNIX-эпохи в момент эпохи тиков |
| 5 | logical_cores | varint |
| 6 | cmdline | UTF-8 |
| 7 | app_version | UTF-8 |
| 8 | host | UTF-8 |
| 9 | os | UTF-8 (`windows-x86_64`) |
| 10 | cpu_brand | UTF-8 |
| 11 | app_info | UTF-8 (строка запуска; добавки во время работы — запись `AppInfo`) |
| 16 | clock kind | varint: 1 `Instant` (QPC на Windows), 2 `Manual`, 3 `Tsc` |
| 17 | ticks_per_second | f64 LE |
| 18 | epoch_tick | u64 LE — ноль оси захвата |
| 19 | invariant_tsc | u8 (0/1) |
| 24 | overhead.zone_pair_ns | f64 LE (калибровка при старте; нет поля — не мерили) |

Пустые строки не пишутся. Зарезервированы (не пишутся в v1.0):
`timer_resolution_ns` (25), `capture_opts.flags` (32),
`capture_opts.callstack_depth` (33).

### 3.3 Кадры и блок

```
кадр  = type u8, len u32 LE, тело[len]
  type 1 BLOCK — тело = блок
  type 2 LZ4   — raw_len u32 LE, затем lz4-блок (lz4_flex block format);
                 распаковка (raw_len ≤ 1 МиБ) — последовательность кадров
                 BLOCK; вложенные LZ4/INDEX запрещены
  type 3 INDEX — индекс файла (§3.5); читатель потока пропускает
  прочие type — пропускаются по len

блок  = stream_id varint  (0 = системный поток: определения, калибровка)
        seq varint        (номер блока в stream_id, без пропусков)
        base_tick u64 LE  (тик первой записи со временем)
        dropped_before varint (событий потеряно перед этим блоком)
        записи до конца тела
```

`seq` + `dropped_before` дают детерминированное обнаружение потерь и в
файле, и в транспорте: разрыв `seq` у потока ОС — потерянные блоки
(анализ закрывает открытые зоны незавершёнными). Для `stream_id = 0`
разрыв `seq` не проверяется: поздний синк получает **преамбулу** —
системные блоки со всеми уже объявленными определениями, — пронумерованную
заново с 0.

### 3.4 Виды записей

Диапазоны: `0x01–0x3F` ядро, `0x40–0x5F` определения, `0x60–0x7F` служебные,
`0x80–0x9F` `prof-alloc`, `0xA0–0xBF` `prof-sys`, `0xC0–0xDF` GPU (резерв),
`0xE0–0xFE` пользовательские расширения, `0xFF` — резерв. Расширения
пишутся через `Profiler::ext_record(kind, timed, payload)`: при
`timed = true` payload предварён `dt`.

**Ядро (в блоках потока конкретного треда).** Кадры, отсчёты графиков и
аннотации пишутся в поток **того потока ОС**, где вызваны (Фаза 1); в
системном потоке допустимы (старые файлы) — тогда они без треда.

| kind | Имя | Payload |
|---|---|---|
| 0x01 | `ZoneBegin` | dt, callsite |
| 0x02 | `ZoneEnd` | dt, [flags varint: бит 0 — «незавершена»: конец синтезирован (забытый гард, `mem::forget`)] |
| 0x03 | `ZoneBeginEx` | dt, callsite, flags varint (бит 0 text, 1 value, 2 color, 3 callstack), [text: str], [value], [color u32], [callstack_id varint] — поля в порядке битов, только отмеченные |
| 0x04 | `ZoneText` | text: str — дописывается к тексту самой внутренней открытой зоны через `\n` |
| 0x05 | `ZoneValue` | value — к самой внутренней открытой зоне (заменяет) |
| 0x06 | `ZoneColor` | color u32 — к самой внутренней открытой зоне (перекрывает цвет колсайта) |
| 0x08 | `FrameMark` | dt, frame_set — непрерывный набор: кадр = от отметки до следующей |
| 0x09 | `FrameStart` | dt, frame_set — разрывный набор: начало кадра |
| 0x0A | `FrameEnd` | dt, frame_set — конец кадра (начало без конца закрывается следующим началом) |
| 0x0B | `FrameImage` | резерв |
| 0x10 | `Plot` | dt, plot_id, f64 LE, [flags varint: бит 0 — значение есть **прирост** монотонного счётчика; накопление считает анализ] |
| 0x11 | `Message` | dt, level u8 (0 trace … 4 error), color u32, text: str, [callstack_id varint, 0 — нет], [callsite varint] |
| 0x18 | `LockWait` | dt, lock callsite, instance varint — ждёт (только при конкуренции) |
| 0x19 | `LockObtain` | dt, lock callsite, instance varint, [flags varint: бит 0 — разделяемо] |
| 0x1A | `LockRelease` | dt, lock callsite, instance varint |
| 0x1B | `LockMark` | dt, lock callsite, instance varint, site callsite — место захвата (при конкуренции) |
| 0x20 / 0x21 | `FiberEnter` / `FiberLeave` | резерв |
| 0x28 | `Annotation` | dt (начало), duration varint (тики), color u32, text: str |

`value` (для `ZoneBeginEx`/`ZoneValue`) = тег u8 + значение: 0 — i64
zigzag varint, 1 — u64 varint, 2 — f64 LE.

**Определения (`0x40–0x5F`, в системном потоке 0).** Не теряются никогда:
живут в интернере процесса, а не в кольце; каждый слив несёт новые,
поздний синк — все (преамбула); повтор определения безвреден.

| kind | Имя | Payload |
|---|---|---|
| 0x40 | `DefCallsite` | id, name: str, function: str, file: str, line varint, color u32, role u8 (0 zone, 1 frame, 2 plot, 3 message, 4 lock, 5 annotation), [category: str] |
| 0x41 | `DefString` | резерв |
| 0x42 | `DefThread` | stream_id, os_tid varint (id потока ОС), name: str, [group: str], [sort_hint zigzag], [is_fiber u8] |
| 0x43 | `ThreadRename` | stream_id, name: str |
| 0x44 | `DefFrameSet` | резерв (бюджет набора — Фаза 2) |
| 0x45 | `DefPlot` | id (колсайт графика), format u8 (0 number, 1 memory, 2 percent, 3 duration), style u8 (0 line, 1 step, 2 fill), color u32, [value_type u8: 0 f64, 1 целые] |
| 0x46–0x4B, 0x4D | `DefLock`, `DefPool`, `DefModule`, `DefCallstack`, `DefSymbol`, `DefParam`, `DefGpuContext` | резерв |
| 0x4C | `AppInfo` | text: str |

**Служебные (`0x60–0x7F`).**

| kind | Имя | Payload |
|---|---|---|
| 0x60 | `ClockCalib` | tick u64 LE, os_ns u64 LE — монотонное время ОС, нс от эпохи процесса (при TSC раз в секунду, в системном потоке) |
| 0x61 | `Gap` | stream_id, from_tick u64 LE, to_tick u64 LE, events varint, bytes varint, reason varint (1 — кольцо полно, 2 — транспорт), [open_depth varint — открытых зон у производителя при возобновлении: анализ закрывает свои более глубокие открытые зоны незавершёнными, а оставшиеся помечает «пересекла потерю»] |
| 0x62 | `DropReport` | stream_id, total_dropped |
| 0x63 | `ThreadExit` | stream_id — поток завершён, кольцо слито целиком |
| 0x64 | `ParamValue` | резерв |
| 0x65 | `Heartbeat` | резерв |
| 0x66 | `EndOfStream` | резерв |

**`prof-alloc` (`0x80–`):** `Alloc {dt, ptr u64, size, align, pool, callstack_id}`,
`Free {dt, ptr, pool}`, `Realloc {dt, old_ptr, new_ptr, new_size, pool, callstack}`,
`MemSampleMark` (при семплинге аллокаций: вес записи = N байт) — план.

**`prof-sys` (`0xA0–`):** `CpuSample {tick, os_tid, cpu, callstack_id}`,
`ContextSwitch {tick, cpu, old_tid, new_tid, old_state, wait_reason, new_prio}`,
`ThreadWakeup {tick, tid, waker_tid}`, `CpuTopology {package, core, logical}`,
`CpuUsage {tick, per-core %}`, `ExternalThread {os_tid, pid, name}` — план.

**GPU (`0xC0–`), резерв:** `GpuZoneBegin/End {query_id, callsite, cpu_tick}`,
`GpuTime {query_id, gpu_tick}`, `GpuCalib`.

### 3.5 Файл захвата `.prof`

```
[ заголовок ][ кадры BLOCK или LZ4 ... ][ кадр INDEX ][ FOOTER ]
FOOTER (32 байта) = magic b"PROFIDX1", index_offset u64 LE (смещение
                    **кадра** INDEX), index_len u64 LE (длина тела),
                    crc32 u32 LE (IEEE, тела индекса),
                    flags u32 LE (бит 0 — блоки в сегментах LZ4)
INDEX (тело)      = секции: tag varint, len varint, body[len]; неизвестные
                    секции пропускаются
  1 BLOCKS      count, затем на блок: stream_id, offset (смещение кадра,
                для сжатого — сегмента), first_tick, last_tick, records
  2 FRAMES      count, затем: frame_set, event u8 (0 mark, 1 start,
                2 end), tick, offset
  3 ANNOTATIONS count, затем: start_tick, end_tick, color u32, text: str
                (аннотации пользователя — закладки вьюера)
```

Файл пишется потоком (append): по умолчанию блоки копятся в сегмент и
сжимаются lz4 (`lz4_flex`, безопасный режим) по ~256 КиБ или раз в
`flush_interval` (100 мс) — столько теряется при `kill -9`. Индекс и футер
— при закрытии (`Profiler::remove_sink`/`shutdown`). Нет футера (крах) —
загрузчик читает до последнего целого кадра и восстанавливает индекс
сканированием (`export::file_index`). Без фичи `compress` писатель пишет
кадры BLOCK, а сжатые сегменты при чтении пропускаются как испорченные.
Golden-файлы формата лежат в `prof-core/tests/golden/` и ломать их нельзя
без смены major.

---

## 4. Архитектура записи

### 4.1 Горячий путь

```
макрос ─► is_armed() [relaxed load] ─► slot.id (callsite уже интернирован)
       ─► clock.raw() ─► TLS ThreadRing.push(2 слова) ─► release-store head
```

**Кольцо потока — безопасный SPSC на `Box<[AtomicU64]>`.** Продюсер (сам тред)
пишет слова `store(Relaxed)` и публикует `head.store(Release)`; потребитель
(коллектор) читает `head.load(Acquire)`, копирует слова, публикует
`tail.store(Release)`. На x86 это обычные `mov`. Код безопасный, `unsafe` нет,
данные видны коллектору сразу — проблема «хвост треда невидим до следующей
зоны» исчезает.

Формат слова в кольце (фиксированный внутри процесса, не wire-формат;
`prof_core::raw`, таблица раскладок — в документации модуля):

```
word0 = kind:8 | len_words:8 | aux:16 | id:32   (id — колсайт/набор/ряд, aux — глубина/уровень)
word1 = tick: u64
далее len_words − 1 слов payload (значение plot, цвет, длина + текст по 8 байт LE)
```

Запись не длиннее 256 слов (текст зоны ≤ 1024 байт, сообщения ≤ 1984
байт — обрезаются по границе символа). Кольцо — степень двойки слов, запись
может переходить через конец (индексы по маске).

Продюсер кэширует `tail` и перечитывает его только когда кэш говорит «места нет».
Нет места — событие отбрасывается, `dropped += 1` (счётчик своего кольца,
общего счётчика на горячем пути нет), а для `ZoneBegin` guard запоминает «не
записано» и `ZoneEnd` тоже не пишется (пары не рвутся). При возобновлении
продюсер пишет сырую запись `GAP` (число потерь, тик первой, открытая
глубина) — коллектор перекодирует её в `Gap`, а счётчик — в
`dropped_before` блока. Потерянный конец зоны закрывает `Gap.open_depth`.

### 4.2 Коллектор

Фоновый поток `prof-collector` (запускается `Profiler::start()` или
неявно первым синком). Каждые `drain_interval` (по умолчанию 1 мс, адаптивно
до 10 мс в простое):

1. Обходит реестр колец (`Vec<Arc<ThreadRing>>` за `RwLock`, запись в реестр
   только при регистрации/выходе треда).
2. Транскодирует сырые слова в wire-блоки (varint, дельты) — дорогая работа
   ушла с горячего пути.
3. Применяет фильтры коллектора (§4.6).
4. Раздаёт один `Snapshot` (блоки + полные таблицы определений) синкам:
   `trait Sink: Send { fn on_snapshot(&mut self, &Snapshot); fn on_close(&mut self) {} }`.
   Новому синку сначала — преамбула со всеми уже объявленными
   определениями (`on_defs` спеки выражен ею). Синки из коробки:
   `Collector` (живой `Capture` для панели, бэклог в бюджете, drop-oldest),
   `export::StreamRecorder` (файл), `ChannelSink` (тесты), `ShmSink`
   (`prof-shm`, Фаза 4).

Реализация Фазы 1: реестр — новые кольца в `Mutex<Vec<…>>` (запись только
при регистрации потока), список колец коллектора — у коллектора (под его
блокировкой сливы сериализованы). Фильтры коллектора (п. 3) — Фаза 2.
При плотном потоке (слив ≥ 64 КиБ) коллектор не спит: квант таймера
Windows (~15 мс) иначе переполняет кольца.

Без коллектора (тесты, однопоточные утилиты) — `Profiler::drain_now()`
делает то же синхронно (`Profiler::sync()` дополнительно возвращает слив).

### 4.3 Бюджет памяти и политика потерь

- Кольцо на тред: по умолчанию 32 Ki слов (256 КиБ). Глобальный бюджет
  (`ProfilerConfig::memory_budget`, 64 МиБ) делится между кольцами и backlog
  синков; новые треды при исчерпании получают кольцо меньшего размера
  (минимум 4 Ki слов) — никогда не «без кольца», чтобы тред был виден.
- Политика: **drop-newest** на горячем пути (дёшево и не требует блокировок),
  **drop-oldest-block** в backlog синков (история для позднего подключения).
- Определения (callsite, строки, треды) не теряются никогда: они живут в
  интернере, а не в кольце, и переотправляются при подключении.

### 4.4 Выход треда

TLS-деструктор ставит флаг `closed` в `ThreadRing`. Кольцо живёт в `Arc`
реестра, коллектор дочитывает его, пишет `ThreadExit` и удаляет. Незакрытые
зоны закрываются анализатором по `ThreadExit` с пометкой `unterminated`.
TLS-деструктор после разрушения TLS (поздние деструкторы) — `try_with`,
без паники.

### 4.5 Часы

- `Clock::Tsc` (фича `tsc`, крейт `quanta`): `raw()` — rdtsc (~7 нс), без
  перевода в нс на горячем пути. Требует invariant TSC (quanta проверяет
  CPUID; нет — откат на `Os`).
- `Clock::Os`: `Instant` (на Windows — QPC, ~15–25 нс).
- `Clock::Manual`: для тестов, как сейчас `Profiler::manual`.
- Калибровка: в заголовке `ticks_per_second` и `epoch_tick`; коллектор раз
  в секунду пишет `ClockCalib {tick, os_ns}`; анализатор строит кусочно-
  линейное отображение тик→нс (устойчиво к дрейфу). Внешние источники
  (ETW — QPC, GPU) переводятся в ту же шкалу через калибровочные пары.
- Калибровка накладных расходов: при `start()` 100 000 пустых пар begin/end
  в изолированном кольце, медиана → `overhead.zone_pair_ns` в заголовке.

### 4.6 Управление объёмом записи

- **Per-callsite флаги.** `LocationSlot` получает `AtomicU8 state`:
  `On | Off | Sampled(1/N)`. Проверяется после `is_armed` одной загрузкой
  из того же кэш-линии, что и id. Viewer может «выключить эту зону»
  (CONTROL-сообщение), CLI — через конфиг.
- **Минимальная длительность** (фильтр коллектора): пары `Begin/End` без
  детей короче `min_zone_ns` выбрасываются при транскодировании и
  учитываются агрегатом `FilteredStats {callsite, count, total}` —
  статистика остаётся честной, объём потока падает.
- **Авто-mute** (опция, по умолчанию выкл.): коллектор видит callsite с
  > 1 млн вызовов/с и средним < 5×`zone_pair_ns` — переводит в `Sampled`
  и пишет insight «инструментация дороже работы».
- **Режим «по требованию»** (как Tracy on-demand): `ARMED` включается только
  пока подключён viewer или активен файловый синк.

### 4.7 Кадры, async, параметры

- `frame_mark!()` — основной набор `"frame"`; `frame_mark!("render")` —
  вторичный; `frame_start!("load")`/`frame_end!("load")` — разрывные.
  Бюджет набора: `FrameSet::budget(Duration)`.
- Async: guard остаётся `!Send`. Для `async fn` — `#[profile]` оборачивает
  future в `Instrumented<F>`: на каждый `poll` пишет `FiberEnter{task_id}` /
  зону poll / `FiberLeave`. Анализатор строит логическую лейну задачи
  (как fibers в Tracy) поверх физических тредов. `prof-tracing` делает
  то же для span-ов с `.instrument()`.
- Live-параметры: `param!("physics.substeps", 4, 1..=16)` — значение хранится
  в `AtomicU64`, viewer меняет через CONTROL, программа читает `.get()`.

### 4.8 Выключение во время компиляции

Фича `enabled` выключена — макросы разворачиваются в `prof_core::NoopGuard`
(ZST) и не вычисляют аргументы; `#[profile]` — ничего не делает;
`Profiler` и анализ компилируются (нужны viewer-у и CLI).

---

## 5. Анализ (`prof_core::analysis`)

### 5.1 Индексированный `Capture`

- Лейна треда хранит зоны колоночно: `start: Vec<u64>` (нс), `end`, `callsite:
  Vec<u32>`, `depth: Vec<u16>`, `parent: Vec<u32>`, `extra: Vec<u32>` (индекс
  в таблицу текста/значения/цвета, `u32::MAX` — нет). Цель ≤ 32 байт/зону.
- На каждую глубину — отсортированный по `start` массив индексов: запрос окна
  `[t0,t1)` = два бинарных поиска на глубину.
- **LOD:** на каждую глубину — пирамида «сводных» сегментов (уровни 2^k нс):
  отрезки, слитые из зон короче уровня, со счётчиком и доминирующим callsite.
  Таймлайн выбирает уровень по масштабу (≈ 1 px) — отрисовка
  O(видимые пиксели), а не O(зоны).
- Инкрементальный ingest: блоки дописываются; незакрытые зоны живут в
  стеке открытых на тред; `retain_since` удаляет старые блоки лейн, сохраняя
  честное self-время зон на границе (как сейчас).

### 5.2 Статистика

Ключ группировки — callsite; опционально «callsite + текст» или
«callsite + родитель». Для окна и для всего захвата:
count, total, self, min, max, mean, stddev, median, p90/p95/p99, доля от окна,
вызовов на кадр (mean/max). Реализация:

- глобальные агрегаты — инкрементально при ingest (count/total/self/min/max/
  sum²) + лог-гистограмма (HDR-подобная, 2^(1/16) бакеты, 1 нс … 1000 с)
  на callsite → перцентили с ошибкой ≤ 4.5% без хранения выборки;
- окно — точные перцентили по требованию (выборка длительностей +
  `select_nth_unstable`), считаются в фоне с отменой, кэш по (окно, фильтр);
- разрезы: по треду, по кадру (статистика «на кадр»), по родителю.

### 5.3 Кадры

Для набора: времена кадров, распределение, среднее/медиана/p95/p99/max.
**Фриз (hitch):** кадр > бюджета ИЛИ > `k × скользящая медиана` (k = 2 по
умолчанию, окно 120 кадров). Для каждого фриза — «виновники»: callsite-ы с
наибольшим превышением self-времени над их медианой-на-кадр. Worst-N кадров,
гистограмма, «дрожание» (стандартное отклонение соседних разностей).

### 5.4 Накладные расходы

- Оценка инструментации на callsite: `count × zone_pair_ns`; доля от
  total родителя. Порог по умолчанию 5% → insight.
- Собственные расходы профайлера: CPU-время коллектора, байт/с, события/с,
  потери, размер колец — пишутся plot-ами в системный поток
  (`prof.events_per_s`, `prof.bytes_per_s`, `prof.dropped`).

### 5.5 Блокировки

Для lock_id: интервалы ожидания (`Wait→Obtain`), удержания (`Obtain→Release`),
кто держал во время ожидания. Метрики: суммарное/максимальное ожидание,
доля времени треда в ожидании, «горячие места захвата» (`LockMark` callsite),
удержание > порога.

### 5.6 Память

Живое множество `ptr → alloc` (hash map), график занятой памяти на пул,
пик и момент пика, утечки (живые на конец захвата, сгруппированы по
callstack), churn (аллокаций/байт на кадр и на callsite), распределение
размеров, «дельта по зоне»: аллокация приписывается самой внутренней открытой
зоне того же треда в момент события → alloc count/bytes/net на callsite.
Фрагментация — карта адресного пространства (поздно).

### 5.7 Утилизация и планировщик

Без `prof-sys`: занятость треда = покрытие верхнеуровневыми зонами. С
`prof-sys`: состояния running/ready (preempted)/waiting с причиной, CPU
usage по ядрам, миграции между ядрами, семплы → «что делал тред внутри зоны».
Critical path (цепочка wakeup-ов от конца кадра назад) — поздняя фаза.

### 5.8 Поиск и сравнение

- **Find-zone:** callsite или регулярка по имени/тексту → все экземпляры,
  гистограмма (лин/лог), группировка по тексту/треду/родителю, переход к
  экземпляру, выбор диапазона гистограммы → фильтр экземпляров.
- **Compare:** два захвата сопоставляются по ключу `(name, file, function)`
  (line не участвует — устойчивость к правкам). Для каждого — Δ mean/median/
  p95/count-на-кадр, относительное изменение, шумовая оценка по разбросу
  на кадр (bootstrap 200 итераций); флаг «значимо», если |Δ| > 3σ и > порога.

---

## 6. Гигиена и insights

```rust
pub struct Insight {
    pub rule: &'static str,          // "frame.hitch", "zone.budget", ...
    pub severity: Severity,          // Info | Warn | Error
    pub title: String,
    pub detail: String,
    pub metric: f64, pub threshold: Option<f64>,
    pub evidence: Vec<Evidence>,     // TimeRange, Callsite, Thread, Frame, Lock, Callstack
}
pub trait Rule: Send + Sync {
    fn id(&self) -> &'static str;
    fn evaluate(&self, capture: &Capture, ctx: &InsightCtx) -> Vec<Insight>;
}
pub fn run_insights(capture: &Capture, budgets: &Budgets, baseline: Option<&Capture>) -> Report;
```

Встроенные правила:

| id | Что ловит |
|---|---|
| `frame.hitch` | кадры > бюджета / > k·median, с виновниками |
| `frame.budget` | p95/p99 кадра > бюджета набора |
| `zone.budget` | callsite нарушает бюджет (p95, max, total-на-кадр) |
| `zone.regression` | ухудшение относительно baseline (значимое) |
| `overhead.instrumentation` | инструментация > 5% родителя; кандидаты на `Sampled` |
| `overhead.profiler` | потери, превышение бюджета памяти, коллектор > 2% CPU |
| `thread.starved` | тред в ready/preempted > X% (нужен `prof-sys`) |
| `thread.idle_main` | главный тред ждёт внутри кадра > X% |
| `lock.hotspot` | суммарное ожидание / макс ожидание > порога |
| `lock.long_hold` | удержание > порога |
| `alloc.churn` | аллокаций на кадр > порога, горячие callsite |
| `alloc.leak` | рост живой памяти без возврата за N кадров; живые на выходе |
| `data.loss` | `Gap` в захвате — все остальные выводы помечаются «неполные данные» |
| `data.restricted` | `Info`: колсайты выключены / прорежены (§4.6, записи `CallsiteState`) и зоны, выброшенные `min_zone_ns` (`FilteredZones`) — их счётчики занижены намеренно |

`Budgets` — TOML (serde):

```toml
[frame.main]   budget_ms = 16.6   p99_ms = 20
[zone."render::draw"]  p95_us = 800  per_frame_ms = 2
[alloc]        per_frame_max = 200
[lock."assets"] wait_total_pct = 1
[regression]   rel = 0.10  min_abs_us = 50
```

CLI `prof` (крейт `prof-cli`):

```
prof check  run.prof --budgets budgets.toml [--baseline base.prof] [--format md|json|junit]
prof stats  run.prof [--frame main] [--top 30] [--by thread]
prof diff   base.prof run.prof
prof export run.prof --chrome out.json | --perfetto out.pftrace
prof info   run.prof        # заголовок, треды, потери, overhead
```

Код выхода: 0 — ок, 1 — есть `Error`, 2 — ошибка чтения. Тот же `Report`
показывает панель Insights в UI.

---

## 7. Транспорт через xshm (`prof-shm`)

### 7.1 Что даёт xshm и что из этого следует

xshm (v0.7): каналы по 2 МиБ в каждую сторону, SPSC, сообщение 2…65 535
байт, не больше 500 сообщений в кольце, **перезапись старейшего при
переполнении**, Auto-режим с очередью отправки (по умолчанию 256, при
переполнении выбрасывает старейшее + `on_overflow`), Dispatch-режим (лобби +
выделенный канал на клиента, число клиентов не ограничено, регистрация
`{pid, revision, name}`), `is_process_alive(pid)`, только Windows x86/x64,
имена `Local\` (сессия) или `Global\`.

Следствия:
1. Перезапись старейшего ломает целостность потока — продюсер обязан **никогда
   не доводить кольцо до переполнения**. Решение — кредитное управление
   потоком (§7.4). Любая потеря всё равно обнаруживается по `msg_seq`.
2. Блоки ≤ 60 КиБ → одно сообщение = один или несколько целых блоков.
3. Лобби = один viewer на имя. Viewer — сервер (`DispatchServer`), продюсеры —
   клиенты (`DispatchClient`). `DispatchClient` не переподключается сам —
   `prof-shm` пересоздаёт его в своём цикле.
4. `prof-shm` использует только безопасный API xshm → `forbid(unsafe_code)`.

### 7.2 Обнаружение и роли

- Имя лобби: `Local\prof.lobby` по умолчанию; переопределяется
  `PROF_SHM_LOBBY` или `ShmConfig::lobby`. Viewer из другой сессии/службы —
  `Global\...` (нужны права).
- Продюсер: фоновый тред `prof-shm` с автоматом
  `Idle → Registering → Streaming → (Draining) → Idle`.
  В `Idle` раз в `attach_poll` (500 мс) пытается `DispatchClient::connect`
  с коротким `lobby_timeout` (50 мс). Нет лобби — спит дальше, ноль нагрузки.
- Регистрация: `ClientRegistration { pid, revision: SHM_PROTO_REV, name:
  "<app_name> (<exe>)" }`. Несовпадение `revision` по major — viewer шлёт
  `BYE{reason: Version}` и отключает.

### 7.3 Сообщения

Каждое сообщение xshm = `ShmHeader` + payload:

```
ShmHeader { magic: u16 = 0x5046 ('PF'), ty: u8, flags: u8, msg_seq: u32 }
```

Продюсер → viewer:

| ty | Имя | Payload |
|---|---|---|
| 1 | `HELLO` | заголовок потока (§3.2) целиком, shm-возможности, размер истории |
| 2 | `DEFS` | записи определений (при подключении — все, дальше — новые) |
| 3 | `DATA` | 1..n блоков; флаг `BACKLOG` для истории |
| 4 | `BACKLOG_END` | история отправлена, дальше live |
| 5 | `GAP` | продюсер выбросил данные: stream_id, диапазон, байты |
| 6 | `HEARTBEAT` | раз в 1 с при отсутствии данных |
| 7 | `BYE` | нормальное завершение (выход процесса, `Producer::stop`) |

Viewer → продюсер:

| ty | Имя | Payload |
|---|---|---|
| 64 | `WELCOME` | принятая версия, окно кредитов, желаемый режим (history/live) |
| 65 | `CREDIT` | `acked_msg_seq`, `acked_bytes` (накопительные) |
| 66 | `CONTROL` | start/stop записи, per-callsite On/Off/Sampled, callstack depth, включить alloc/sys, `min_zone_ns` |
| 67 | `PARAM_SET` | id, значение live-параметра |
| 68 | `RESYNC` | прислать все определения заново |
| 69 | `BYE` | viewer закрывается/отключает клиента |

### 7.4 Управление потоком и потери

- Окно продюсера: `in_flight_msgs ≤ 200` (< 500 лимита кольца и < очереди
  Auto, которую `prof-shm` выставляет в 512) и `in_flight_bytes ≤ 1.5 МиБ`
  (< 2 МиБ кольца). Пока окно полно — сообщения копятся в backlog продюсера.
  Так кольцо xshm не переполняется, `on_overflow` не срабатывает никогда
  (срабатывание = баг, счётчик в `ShmStats` и insight `overhead.profiler`).
- Viewer шлёт `CREDIT` каждые 32 сообщения или 5 мс.
- Backlog продюсера ограничен `shm_backlog` (по умолчанию 32 МиБ, входит в
  глобальный бюджет). Переполнение → выбрасываем **старейшие DATA-блоки**
  (не определения), шлём `GAP`. Viewer видит дыру на таймлайне.
- Детектор на viewer-е: разрыв `msg_seq` или `seq` блока → `Gap` в захвате.
- Пропускная способность: декод viewer-а ≥ 300 МБ/с; поток 10 млн событий/с
  ≈ 60–80 МБ/с после varint — запас ×4.

### 7.5 Подключение в любой момент, история

- Продюсер держит «историю» — кольцо последних закодированных блоков
  (`history: Duration | bytes`, по умолчанию 30 с / 32 МиБ) и полный
  интернер определений.
- При подключении: `HELLO` → `DEFS` (всё) → `DATA{BACKLOG}`… → `BACKLOG_END` →
  live. Viewer может запросить `live-only` в `WELCOME`.
- Режимы продюсера: `Always` (пишет всегда, история доступна) и `OnDemand`
  (`ARMED` включается при подключении viewer-а; до этого стоимость — только
  выключенный путь).

### 7.6 Несколько продюсеров и отключения

- Viewer показывает список сессий: pid, имя, статус (streaming / idle /
  exited / crashed), скорость, потери. У каждой сессии свой `Capture` и своё
  пространство id.
- Отсоединение viewer-а: продюсер видит `on_disconnect` или отсутствие
  `CREDIT`/`HEARTBEAT` 3 с при непустом окне → бросает клиента, возвращается
  в `Idle`, продолжает писать в историю.
- Крах продюсера: viewer раз в 1 с проверяет `is_process_alive(pid)`; мёртв →
  сессия `crashed`, незакрытые зоны закрываются последним тиком с меткой
  `unterminated`, захват остаётся доступен для анализа и сохранения. Порча
  данных исключена: сообщения xshm атомарны, блоки самодостаточны, битое
  сообщение (`ShmError::Corrupted` → reconnect) = `Gap`.
- Крах viewer-а: продюсер не блокируется ни при каком раскладе — отправка
  только из треда `prof-shm`, горячий путь о транспорте не знает.

### 7.7 Не-Windows

`prof-shm` — `cfg(windows)`; на остальных ОС крейт пуст, панель в процессе и
файлы работают. Сетевой/unix-socket транспорт — открытый вопрос (§12).

---

### 7.8 Уточнения после доработки xshm (24.09.2026, ветка xshm `feat/try-write`)

В xshm добавлены запись без затирания и оценка места (layout-совместимо с 0.7.0, `SHARED_VERSION` не менялся):
`SharedServer::try_send_to_client` / `SharedClient::try_send_to_server` → `Result<WriteOutcome>` (`Err(QueueFull)` — кольцо не тронуто),
`free_space() -> FreeSpace { bytes, messages }` (консервативная нижняя граница для писателя: `fits(n)` ⇒ следующий `try_*` длины `n` пройдёт),
`wait_for_space(payload_len, timeout)` на событии `SPACE`; `AutoServer/AutoClient::try_send`, `DispatchClient::try_send`,
`DispatchServer::try_send_to(id, ..)`, `free_space(id) -> Option<FreeSpace>`; из корня экспортированы `RING_CAPACITY`, `MAX_MESSAGES`,
`MAX_MESSAGE_SIZE`, `MIN_MESSAGE_SIZE`, `MESSAGE_HEADER_SIZE`. Замеры: `try_write` ≈ `write` (28–163 нс по размеру), `QueueFull` 3 нс, `free_space` ≈ 1 нс.

Следствия для `prof-shm` (нормативно, заменяет противоречащее в §7.4–7.6):
- Основной механизм — `try_send` + `free_space().max_payload()` для упаковки блоков; окно подтверждений — страховка. На канале prof-shm **только** `try_send` (обычный `send` может вытеснить ранее записанные lossless-сообщения).
- Лимиты: payload 2…65 535 Б, кадр = 4 Б + payload, ≤ 500 сообщений и 2 МиБ на кольцо. Блок потока ≤ 60 КиБ укладывается в одно сообщение.
- `DispatchClientHandler` не уведомляет «место появилось» — продюсер повторяет `try_send` в своём цикле (оценка места обновляется не реже `poll_timeout`).
- Гарантия «без потерь» — в пределах одного подключения: reconnect сбрасывает кольца → после переподключения продюсер начинает с полного `DefCallsite/DefThread`-преамбулы и `Gap` о пропуске.
- **Обнаружение смерти пира (реализовано в xshm `d3b5df1`):** стороны обмениваются PID при handshake и держат handle процесса пира; смерть видна за 1–4 мс через `DispatchClientHandler::on_disconnect_reason(DisconnectReason::PeerDied)` (продюсер → `Idle`) и `DispatchHandler::on_client_disconnect_reason(id, PeerDied)` / `DispatchServer::is_client_alive(id)` (viewer). Хвост кольца доставляется до `PeerDied`. Опрос `is_process_alive` по PID из §7.6 не использовать. `is_peer_alive() == None` (старый пир / handle не открылся, напр. `Global\` без прав) — страхуемся heartbeat-таймаутом 3 с и таймаутом `wait_for_space`. `ShmError::PeerDied` — новый вариант (enum не `non_exhaustive`).
- Известное ограничение xshm: `SharedServer`/`SharedClient` автоматически `Sync`, `send/try_send` принимают `&self` → два потока через `Arc` могут писать в одно SPSC-кольцо; в prof-shm писатель в кольцо — ровно один поток (коллектор).

## 8. UI: `egui-prof` и `prof-viewer`

### 8.1 Архитектура

`egui-prof` собран из компонентов egui-custom-mods (§9) и не знает, откуда данные: `trait CaptureSource { fn poll(&mut self) -> Update; fn control(&self, Control); fn meta(&self) -> &SessionMeta; }`.
Реализации: `LiveSource` (in-process `CaptureSink`), `ShmSession`
(фича `shm`), `FileSource`. `ProfilerPanel` — набор вкладок/доков над одним
`Capture` + общим `Selection` (окно времени, выбранный callsite, тред, кадр).
Тема — `ProfileTheme`, маппинг палитры — мост `widgets::prof_theme` в
`egui-theme-kit` (правило workspace). Тяжёлые вычисления (статистика окна,
find-zone, compare, insights) — в фоновом треде с отменой; UI рисует последний
готовый результат.

`prof-viewer` = eframe-приложение: список сессий shm (лобби), открыть/сохранить
`.prof`, несколько захватов во вкладках (`egui-tabs`), символизация через
`prof-symbols`, настройки подключения, перетаскивание файла.

### 8.2 Представления

| Вид | Содержание |
|---|---|
| Frame bar | столбики кадров выбранного набора, линия бюджета, цвет по «фризности», выбор диапазона кадров, мини-карта всей сессии |
| Timeline | лейны тредов (сворачиваются, сортируются, группы), зоны с LOD, async-лейны, лейны plot-ов, метки сообщений, лейны блокировок (wait/hold), полоса состояний треда и CPU по ядрам (`prof-sys`), GPU (позже), аннотации, линейка времени, измерение отрезка |
| Flamegraph | merged по выбору (окно/кадр/find-zone), top-down и bottom-up, фильтр треда, клик → find-zone |
| Stats | сортируемая таблица (§5.2), фильтр, группировка, колонки по выбору, «на кадр» |
| Find zone | гистограмма (лин/лог), выбор диапазона, таблица экземпляров, группировки |
| Plots | лейны и отдельное окно, формат number/memory/percent/duration |
| Messages | лог с фильтром уровня/треда/текста, переход к моменту, callstack |
| Memory | график по пулам, пик, список аллокаций, утечки по callstack (дерево), churn по зонам, распределение размеров |
| Locks | таблица блокировок, contention-таймлайн, горячие места захвата |
| CPU | состояния тредов, загрузка ядер, семплы → hot functions внутри зоны |
| Compare | два захвата, таблица Δ, наложение гистограмм, наложение frame time |
| Insights | `Report` с переходом к evidence |
| Callstack / Source | стек с символами; исходник с диска (если найден) с подсветкой строки и счётчиками семплов; событие `SourceJump {file, line}` наружу (IDE) |
| Info | заголовок процесса, часы, overhead, потери, скорость потока, параметры |
| Params | live-tweakables |

### 8.3 Взаимодействие

Колесо — масштаб вокруг курсора; перетаскивание — сдвиг; Shift+drag —
выбор диапазона; двойной клик по зоне — «вписать зону»; Ctrl+F — find-zone по
имени под курсором; клавиши `W/S` масштаб, `A/D` сдвиг (как в Tracy); «к
хвосту»/пауза для живых сессий; клик по кадру — окно = кадр; правый клик по
зоне — меню (find, выключить callsite, flamegraph отсюда, копировать);
закладки/аннотации с текстом сохраняются в секцию файла.

### 8.4 Цели производительности

60 fps на 10 млн зон (1080p, 16 тредов): таймлайн ≤ 4 мс/кадр, O(пиксели) через
LOD; ни одного прохода по всем зонам в UI-треде; ingest живой сессии ≤ 2 мс
на кадр UI (остальное — фоновый тред); память ≤ 40 байт/зону в viewer-е.

---

## 9. Использование компонентов egui-custom-mods

Правило: `egui-prof` и `prof-viewer` не пишут своих таблиц, деревьев, вкладок,
окон, диалогов и графов. Всё, что не является специфичной для профайлера
отрисовкой (таймлайн, flamegraph, frame bar, гистограммы, plot-лейны), берётся
из крейтов workspace. Своя отрисовка — только там, где компонента нет. Цвета
идут через `*Theme` компонентов, палитра — через мосты `egui-theme-kit`.

### 9.1 Вид → компонент

| Вид / элемент | Компонент | Как используется |
|---|---|---|
| Stats table (§5.2) | `egui-vtable` | `TableRowCtx<StatsCtx>`: ctx = единицы/формат времени; `sort_external` + пересортировка в фоне; `CellKind::Badge` для «hitch/budget»; `hover_text` — полная статистика; Ctrl+C → TSV; `key()` = callsite id, выбор переживает обновления |
| Messages log | `egui-vtable` + `egui-mods-core::RetentionBuffer` | стриминг с `auto_scroll_on_append`, `apply_eviction`, фильтр `matches`, `Badge` для уровня (INFO/WARN/ERR), `RowStyle.fg` = цвет сообщения |
| Find-zone: список экземпляров | `egui-vtable` | строки = индексы экземпляров, `double_clicked` → перейти на таймлайне |
| Memory: аллокации, утечки | `egui-vtable` (плоские списки), `egui-vtree` (утечки по callstack) | вкладки внутри окна Memory |
| Locks: список блокировок, ожидания | `egui-vtable` | колонки wait total/max, hold max, contention %; `Badge` для hotspot |
| Insights | `egui-vtable` (+ окно деталей) | `Badge` severity, `activated` → evidence |
| Compare: таблица Δ | `egui-vtable` | `CellStyle.fg` зелёный/красный по знаку Δ, `Arrow(Up/Down)` |
| Call tree top-down / bottom-up | `egui-vtree` | `TreeArena<CallNode>`, ленивые поддеревья (`set_expandable` + `toggled_expand`) для больших деревьев, сортировка по total/self внутри родителя, фильтр по имени с автораскрытием предков |
| Callstack (сообщение, аллокация, семпл) | `egui-vtree` или `egui-vtable` | кадр стека = строка; `activated` → Source view |
| Переключатель видов в панели | `egui-tabs` | `TabControl<ViewTab>`; `Badge::count` = число insights / потерь; status-точка `Warning` при `Gap` |
| Несколько захватов / сессий, Compare | `egui-tabs` | вкладка = захват или живая сессия; `status`: `Active` (streaming) / `Inactive` (файл) / `Error` (процесс упал) / `Dirty` (несохранённая живая сессия); `defer_close` + свой `egui-modal` «сохранить?»; hover-preview (`PreviewConfig`, режим `Snapshot`/`Throttled`) показывает frame bar захвата без переключения |
| Плавающие панели: детали зоны, insights, find-zone, callstack, params, info | `egui-window` | `WindowPanel` с `snap`, `close_on_escape`, `maximizable`, `title_bar_extra` (кнопки «закрепить», «обновить»); раскладка сохраняется через `WindowPanel::state/set_state` (+ `egui/persistence`) |
| Раскладка `prof-viewer` | `egui-window` + `egui-tabs` + chrome | центральная область = вкладки захватов; инструменты — окна `egui-window` поверх; безрамочное окно — `egui_theme_kit::chrome::title_bar` |
| Open / Save / Export / Attach to process / Settings / «сохранить живую сессию?» | `egui-modal` | `Modal` + `footer`; в Attach — `egui-vtable` со списком сессий из лобби (pid, имя, скорость); подтверждения — `ModalIcon::Question`/`Warning` |
| Call graph caller → callee | `egui-graph` (фича `graph`) | `Graph<CallsiteId>`: узел = callsite, `subtitle` = self/total, `color` = тепловая шкала; ребро = вызов, `label` = время/число вызовов; `LayoutKind::Layered`, `Direction::TopDown`; `focus_node` из выбора в stats; рекурсия — обратные рёбра во внешнем канале |
| Source view / дизассемблер горячих мест (семплы) | `egui-listing` (фича `listing`) | `ListingSource` поверх файла исходника (строка = линия файла) и поверх дизассемблера модуля (для `prof-sys` семплов); gutter-марки = число семплов; `hint` = доля семплов; `Ctrl+G` — переход; symbol highlight |
| Инспекция байтов | `egui-hex` (фича `hex`) | (а) отладка формата: сырые блоки потока с регионами = записи (`HexRegions`, цвет по kind); (б) карта пула памяти: синтетический источник «адресное пространство пула», регионы = живые аллокации (фрагментация) |
| Выделение строк, история навигации, закладки времени, копирование | `egui-mods-core` | `MultiSelection` в списках; `NavigationHistory` (Alt+←/→ по окнам времени); `Bookmarks` — закладки на тик (quick slots 0–9); `tsv::write_tsv`; `visible_rows` для лейн таймлайна; `atlas_probe` для кэша галлей подписей зон |
| Тема | `egui-theme-kit` | мост `widgets::prof_theme(palette)` (фича `prof`) → `ProfileTheme`; остальные компоненты — существующими мостами (`table_theme`, `tab_theme`, `window_theme`, `graph_theme`, `listing_theme`, `hex_theme`); паки NightRider / DarkOutlet / DayRider переключаются в Settings через `packs()`/`by_id` |
| Таймлайн, flamegraph, frame bar, гистограммы, plot-лейны, мини-карта | своя отрисовка в `egui-prof` | компонента нет; цвета — из `ProfileTheme` |

Семантические цвета профайлера (цвет callsite по хэшу, шкала «тепла», цвет
фриза, бюджетная линия, состояния треда running/ready/waiting, уровни
сообщений) — поля `ProfileTheme`, пресеты `ProfileTheme::dark()/light()`;
мост `prof_theme` переопределяет только хром (фон, текст, линии, выделение,
акцент), как остальные мосты.

### 9.2 Необходимые доработки компонентов

Каждый пункт — предлагаемое дополнение в соответствующий крейт (с тестами,
README и CHANGELOG по правилам workspace). Без них вид работает в упрощённом
виде; помечено, что блокирует.

**egui-vtable**
- `CellKind::Bar { fraction: f32, fill: Color32, text: bool }` — встроенная
  полоса доли (total %, self %) с текстом поверх. Блокирует удобную stats-таблицу.
- `CellKind::Swatch(Color32)` — маленький квадрат цвета callsite/лейна.
- Режим «значения меняются, порядок стабилен»: `values_version` отдельно от
  `rows_version` + `TableConfig::resort_interval` (пересортировка не чаще
  N Гц), чтобы живая статистика не «прыгала» и не сортировалась каждый кадр.
- `TableState::scroll_to_key(key)` — выделить и прокрутить к строке по ключу
  (переход из таймлайна в таблицу).

**egui-vtree**
- Те же `CellKind::Bar`/`Swatch` (через общий `paint`).
- `TreeArena::from_preorder(iter<(depth, T)>)` — быстрая сборка дерева
  вызовов на 100k+ узлов за один проход без поузловых `add_child`.
- `TreeState::expand_path(ids)` и хелпер «раскрыть горячий путь»
  (раскрывать, пока ребёнок ≥ X% родителя).
- Сохранение раскрытия по стабильному ключу (`TreeNode::key()`) при
  пересборке арены, аналог `key()` в vtable.

**egui-tabs**
- Существующего API достаточно для v1. Желательно:
  `TabItem::tooltip_rich` (несколько строк: pid, скорость, потери) и
  `PreviewConfig` на уровне вкладки (разный режим для живой сессии и файла).

**egui-window**
- Сериализуемая раскладка набора окон: `WindowLayout` (`serde`, фича) —
  снимок/восстановление всех `WindowState` по списку id одним вызовом,
  именованные пресеты раскладки («Анализ», «Память», «Live»).
- Докинг к краям области: `.dock(Side)` / прилипание с разделением
  пространства (сейчас есть только snap к краям и соседям). Без этого
  viewer работает на плавающих окнах; см. открытые вопросы.
- `WindowPanel::is_open(ctx, id)` / программное открытие из меню.

**egui-modal**
- Выбор файла отсутствует. Варианты: зависимость `rfd` в `prof-viewer`
  (нативный диалог) или компонент `FilePicker` в `egui-modal`
  (список каталога на `egui-vtable`). Решение — открытый вопрос.
- `Modal::progress(fraction, text)` — неблокирующий прогресс загрузки
  большого файла с кнопкой «Отмена».

**egui-graph**
- `Edge::width` или `EdgeStyle` с толщиной по весу (время вызова).
- Тепловая заливка узла (`Node::fill` помимо полосы вида) или хук
  `GraphView::node_fill`.
- Ограничение графа: хелпер «окрестность узла на k шагов» (граф вызовов
  программы может быть на десятки тысяч callsite-ов, показывается
  подграф вокруг выбранного).

**egui-listing** (опционально)
- `AddrFormat::LineNumber` (или пользовательский форматтер адреса) —
  источник исходника без адресов.
- Heat-колонка: `ListingSource::line_heat(index) -> Option<(f32, Color32)>`
  — полоса доли семплов в gutter.

**egui-hex** (опционально)
- Проверить масштаб `HexRegions` на 10⁵–10⁶ регионов (карта живых
  аллокаций); при необходимости — интервальный индекс регионов.

**egui-mods-core**
- `NavigationHistory<A>` обобщить по якорю (сейчас — адрес `u64`):
  профайлеру нужен якорь «окно времени» `(t0, t1)` + выбранная зона.
- `Bookmarks` подходит как есть (ключ = тик); добавить текст-заметку к
  закладке, если её нет (аннотации §8.3).

**egui-theme-kit**
- Фича `prof` и мост `widgets::prof_theme(&ThemePalette) -> ProfileTheme`
  (зависимость kit → egui-prof, как для остальных мостов); тест
  различимости состояний (running/ready/waiting, уровни сообщений, фриз vs
  норма) на всех трёх паках.

---

## 10. Примеры API

```rust
// Cargo.toml: prof-core = { path = "...", features = ["tsc"] }
use prof_core::prelude::*;

fn main() {
    let profiler = Profiler::builder()
        .clock(ClockKind::Tsc)
        .memory_budget(64 << 20)
        .app_info("game 0.3.1, level=forest")
        .install()                      // один раз на процесс
        .expect("profiler");
    profiler.set_enabled(true);

    #[cfg(windows)]
    let _shm = prof_shm::Producer::start(prof_shm::ShmConfig {
        mode: prof_shm::Mode::OnDemand, ..Default::default()
    });

    loop {
        prof_core::frame_mark!();                 // основной набор "frame"
        update();
        render();
    }
}

#[prof_core::profile]                            // зона по имени функции
fn update() {
    let _z = scope!("physics");
    let _z2 = scope!("broadphase", text = format_args!("{} bodies", n()), color = 0xFF8800);
    zone_value!(n() as i64);                     // к текущей зоне
    plot!("bodies", n() as f64);
    message!(Level::Warn, "slow step: {}", 3);
}

#[prof_core::profile(name = "render", callstack = 8)]
async fn render_async() { /* FiberEnter/Leave на каждый poll */ }

fn render() {
    let _f = frame_scope!("render");              // разрывной кадр: start..end
}

// Блокировки: безопасные обёртки
static ASSETS: prof_core::sync::Mutex<Assets> = prof_core::sync::Mutex::new("assets", Assets::new());
fn load() { let g = ASSETS.lock(); /* LockWait/Obtain/Release + LockMark */ }

// Live-параметр
static SUBSTEPS: prof_core::Param<u32> = prof_core::Param::new("physics.substeps", 4, 1..=16);

// Аллокатор (prof-alloc)
#[global_allocator]
static ALLOC: prof_alloc::ProfAlloc<std::alloc::System> =
    prof_alloc::ProfAlloc::new(std::alloc::System, prof_alloc::Config {
        callstack_depth: 12, sample_bytes: 0 /* 0 = каждая аллокация */,
    });

// Системные события (prof-sys), нужен администратор для kernel ETW
let _sys = prof_sys::start(prof_sys::Config { sampling_hz: 8000, context_switches: true, ..Default::default() });

// tracing
tracing_subscriber::registry().with(prof_tracing::ProfLayer::new()).init();

// Панель в процессе (egui)
let mut panel = egui_prof::ProfilerPanel::live(&profiler);
panel.show(ui);

// Viewer: подключение
let lobby = prof_shm::Lobby::start("Local\\prof.lobby")?;
for s in lobby.sessions() { println!("{} {}", s.pid(), s.name()); }

// Файл и анализ
profiler.add_sink(prof_core::FileSink::create("run.prof")?);
let cap = prof_core::Capture::open("run.prof")?;
let report = prof_core::insights::run(&cap, &Budgets::load("budgets.toml")?, None);
prof_core::export::chrome(&cap, std::fs::File::create("run.json")?)?;
```

Совместимость: `profile_scope!`/`profile_function!`/`profile_frame!` (текущие
имена) остаются алиасами `scope!`/`frame_mark!` до 1.0.

`prof-alloc` — детали: рекурсия блокируется TLS-флагом (аллокации внутри
профайлера не пишутся); запись через API расширений в кольцо треда; стеки —
`RtlCaptureStackBackTrace` (Windows) / frame-pointer walk, дедуп в
`DefCallstack` по хэшу; `sample_bytes > 0` — семплинг по байтам (как
jemalloc prof), вес в `MemSampleMark`; ни одной аллокации в пути аллокатора.

---

## 11. Тестирование

| Уровень | Что |
|---|---|
| Unit | кодек varint/zigzag, каждый kind, интернер, LOD, перцентили vs точные |
| Property (`proptest`) | encode→decode = id; случайные вложенности зон → статистика совпадает с наивным расчётом; случайные потери блоков → декодер не паникует, Gap корректен; retain_since сохраняет self-время |
| Concurrency (`loom`) | SPSC-кольцо на `AtomicU64` (модель с малым размером), реестр колец и выход треда, per-callsite state, кредитное окно |
| Miri | `prof-alloc` (без ОС-вызовов, стек-захват за cfg), unsafe-части `prof-sys`, которые можно изолировать; loom-тесты кольца под miri |
| Golden | `tests/golden/*.prof` + ожидаемый JSON-дамп; бинарная совместимость между версиями minor |
| Fuzz (`cargo-fuzz`) | декодер блока, загрузчик файла (без футера / битый индекс), shm-сообщения, TOML бюджетов |
| Headless UI | `egui::Context::run_ui` с синтетическим `RawInput` (правило workspace): zoom/pan, выбор, find-zone, стабильность при пустом/огромном захвате |
| Интеграция shm | два процесса (`cargo test` + дочерний бинарь): подключение в середине, отключение viewer-а, `kill` продюсера, 3 продюсера, несовпадение версий |
| Бенчи (`divan`) | пустая зона, зона с текстом, plot, выключенный путь, транскодирование, ingest 10 млн, window query, LOD paint (headless). CI-пороги из §1.4, регрессия > 10% — провал |
| Самопрофилирование | viewer профилирует сам себя через `prof-core` (dogfooding) |

---

## 12. Дорожная карта

Размер: S ≈ до недели, M ≈ 1–2 недели, L ≈ 3–4 недели (один разработчик).

### Фаза 0 — фундамент (делает текущий fixer)

Код на момент написания (`prof-core` 0.1: `profiler.rs`, `event.rs`,
`capture.rs`, `location.rs`; `egui-prof`: `view.rs`, `theme.rs`) — чанки
`Vec<Event>` в TLS по 4096 событий, `Mutex<Vec<Chunk>>`, `Instant`-часы,
глобальный интернер callsite-ов, `Capture` со статистикой self/total/max,
панель с таймлайном и таблицей. Хвост чужого треда невидим до его следующей
зоны. Fixer доводит до:

- ограниченные per-thread буферы со счётчиками потерь, flush при выходе треда;
- версионированный теговый length-prefixed поток с калибровкой тиков в заголовке;
- глобальный сериализуемый интернер callsite-ов;
- индексированный `Capture`: запросы окна, инкрементальная статистика,
  перцентили, кадры;
- фича `enabled`, адаптер `tracing`, экспорт Chrome trace;
- панель egui: таймлайн, flamegraph, frame bar, таблица статистики, мини-карта.

**Приёмка Фазы 0 против этой спеки:** зафиксировать расхождения формата с §3
(вид записей, framing блока, диапазоны kind) — если fixer выбрал иначе,
в Фазе 1 формат приводится к §3 до появления первых сохранённых файлов.

### Фаза 1 — ядро записи уровня Tracy (L)

SPSC-кольцо на `AtomicU64` + коллектор + синки; TSC через `quanta`,
калибровка и `ClockCalib`; wire-формат §3 полностью для ядра (зоны с
text/value/color, ZoneText/Value, frame sets разрывные, plots с форматами,
messages с уровнем/цветом); `Gap`/`DropReport`; бюджет памяти; per-callsite
state; `min_zone_ns`; калибровка overhead; `FileSink` + футер-индекс +
восстановление без футера; golden-файлы; fuzz декодера; divan + CI-пороги.
**Приёмка:** пара зон ≤ 20 нс (TSC), 1 нс выключено; loom-тесты кольца
зелёные; 16 тредов × 5 млн зон/с 10 с — потери посчитаны и видны, память
в бюджете; файл после `kill -9` открывается.

### Фаза 2 — анализ и insights (L)

Колоночный `Capture`, LOD-пирамида, лог-гистограммы, точные перцентили окна
в фоне, разрезы по треду/кадру/родителю, hitch-детектор с виновниками,
find-zone, compare с bootstrap, overhead-оценка, `Budgets` (TOML), движок
правил и встроенные правила ядра, `prof-cli` (check/stats/diff/export/info),
экспорт Chrome JSON с фреймами и плотами.
**Приёмка:** ingest 10 млн зон ≤ 2 с, window query ≤ 1 мс; `prof check`
падает на синтетическом нарушении бюджета и регрессии; перцентили в пределах
4.5% от точных (property).

### Фаза 3 — панель egui уровня Tracy (L)

`CaptureSource`, общий `Selection`, все виды §8.2 кроме Memory/Locks/CPU/GPU,
async-лейны (fibers), аннотации, контекстные меню, headless-тесты,
`#[profile]` (sync + async). Перевод текущей самописной таблицы
статистики `egui-prof` на `egui-vtable`, дерева вызовов — на `egui-vtree`,
видов — на `egui-tabs`, панелей — на `egui-window` (§9.1). Доработки
компонентов из §9.2 первой очереди: `CellKind::Bar/Swatch`,
`values_version`/`resort_interval`, `TreeArena::from_preorder`,
`NavigationHistory<A>`, мост `prof_theme`.
**Приёмка:** 60 fps на 10 млн зон в демо; все взаимодействия §8.3 покрыты
headless-тестами.

### Фаза 4 — `prof-shm` и `prof-viewer` (M–L)

Протокол §7 целиком: лобби, автомат продюсера, кредиты, история, `OnDemand`,
CONTROL (вкл/выкл callsite, min_zone_ns), live-параметры, детект краха,
несколько сессий, сохранение живой сессии в `.prof`; приложение viewer
(вкладки захватов `egui-tabs`, окна `egui-window` с сохраняемой раскладкой
`WindowLayout`, диалоги `egui-modal`, call graph `egui-graph`, chrome и паки
`egui-theme-kit`).
**Приёмка:** интеграционные тесты §11 (поздний attach, detach, kill,
3 продюсера, версия); ноль `on_overflow` xshm под нагрузкой 80 МБ/с;
продюсер без viewer-а в `OnDemand` — стоимость выключенного пути.

### Фаза 5 — блокировки и сообщения с callstack (M)

`prof_core::sync::{Mutex, RwLock, Condvar}` (обёртки над std/parking_lot),
LockWait/Obtain/Release/Mark, анализ §5.5, вид Locks, правила `lock.*`;
захват стеков (фича `callstack`), `DefModule`/`DefCallstack`, `prof-symbols`
(PDB через `pdb`, DWARF через `addr2line`), вид Callstack/Source, `SourceJump`.
**Приёмка:** искусственная contention видна с точным holder-ом; стеки
символизируются offline для release-сборки с PDB.

### Фаза 6 — `prof-alloc` (M)

GlobalAlloc-обёртка, пулы, семплинг по байтам, дельта по зонам, утечки, churn,
вид Memory, правила `alloc.*`. Miri на логике, бенч: overhead аллокации
≤ 50 нс без стека, ≤ 300 нс со стеком глубины 12.
**Приёмка:** синтетическая утечка найдена с правильным стеком; сумма
alloc−free = живая память на каждом шаге (property).

### Фаза 7 — `prof-sys` Windows ETW (L)

Kernel logger: SampledProfile + StackWalk, CSwitch, ReadyThread, топология,
CPU usage; перевод QPC → шкала потока; вид CPU, правила `thread.starved`,
семплы внутри зон. Без прав администратора — деградация с понятной ошибкой.
**Приёмка:** на тестовой нагрузке состояния тредов совпадают с WPA ± 1 мс;
семплы 8 кГц без потерь 60 с.

### Фаза 8 — полировка и расширения (по запросу)

Perfetto protobuf, картинки кадров, critical path по wakeup-ам, GPU-зоны
(wgpu timestamp queries первыми), фрагментация памяти, Linux `perf_event`,
сетевой транспорт, сжатие по умолчанию.

### Риски

| Риск | Смягчение |
|---|---|
| Цель ≤ 20 нс недостижима без `unsafe` в TLS-доступе (`thread_local!` + `RefCell` добавляет ~2–4 нс) | `const` thread_local с `Cell`-полями, кэш указателя на `Arc<ThreadRing>`; если не выходит — принять 25 нс или вынести кольцо в опциональный unsafe-крейт `prof-fast` |
| xshm: перезапись старейшего и очередь Auto, выбрасывающая старейшее | кредитное окно §7.4; тест «ноль overflow»; при необходимости — просьба к xshm добавить `try_send` с отказом при нехватке места (без смены архитектуры) |
| xshm только Windows/x86 | shm — Windows-only фича, остальное кроссплатформенно |
| ETW kernel logger требует админа и конфликтует с другими сессиями | отдельный именованный private session где возможно; явная диагностика |
| Объём памяти viewer-а на длинных сессиях | `retain_since`, спил старых блоков в файл, LOD без исходных зон для старых участков |
| Несоответствие формата Фазы 0 и §3 | ревизия формата в начале Фазы 1 до стабилизации файлов |
| TSC не инвариантен (старые CPU, некоторые VM) | автоматический откат на QPC, флаг в заголовке, insight |

### Открытые вопросы к пользователю

1. **Несколько viewer-ов одновременно.** Лобби xshm — одно на имя. Достаточно
   одного viewer-а на сессию пользователя, или нужен «второй наблюдатель»
   (например, CI-агент + человек)? Второй потребует fan-out на продюсере.
2. **Правки в xshm.** Можно ли добавить в xshm неразрушающий
   `try_write`/`free_space()` (отказ вместо перезаписи) и счётчик в Dispatch
   переподключений? Спека работает и без них (кредиты), но с ними проще.
3. **Сетевой транспорт** (TCP/unix socket) для Linux/удалённых машин — нужен
   ли в обозримом будущем, или shm+файлы достаточно?
4. **ETW-обвязка:** писать на `windows-sys` вручную или взять `ferrisetw`
   (готовый, но тяжёлый и со своим `unsafe`)? Или использовать ваш
   `syscalls-rust`?
5. **Порог накладных расходов:** принимаем 20 нс на пару с TSC как жёсткий
   CI-порог, или важнее полная безопасность (тогда реалистично 25–30 нс)?
6. **Размещение `prof-viewer`:** в `egui-custom-mods` (рядом с `egui-prof`,
   workspace — библиотеки виджетов) или отдельный репозиторий/workspace?
7. **Сжатие файлов по умолчанию** (lz4, ×3–5 меньше, +зависимость) — вкл/выкл?
8. **Символизация на стороне продюсера** (`DefSymbol`, удобно для переносимых
   файлов, но дорого в процессе) или только offline в viewer-е по PDB?
9. **Докинг в `prof-viewer`:** достаточно плавающих `egui-window` со
   снапом и сохранением раскладки, или добавляем в `egui-window` настоящий
   докинг к краям (§9.2)? Второе — заметная работа в чужом для профайлера крейте.
10. **Выбор файла:** `rfd` (нативный диалог, внешняя зависимость) или свой
    `FilePicker` в `egui-modal`?
11. **Совместимость имён макросов:** оставить `profile_scope!` как основное имя
   (как в puffin) или перейти на короткие `scope!`/`frame_mark!` с алиасами?

## 13. Решения пользователя (23.09.2026) — обязательны

| # | Вопрос | Решение |
|---|---|---|
| 1 | Несколько viewer-ов | Сейчас один viewer на имя лобби; несколько — позже |
| 2 | Доработка xshm | **Да**: добавить в xshm `try_write` (запись без затирания старого) и `free_space()`; `prof-shm` строится на них, окно подтверждений — только как защита, а не основной механизм |
| 3 | Сетевой транспорт | Не нужен (только xshm + файлы) |
| 4 | ETW | **`windows-sys`** (в `prof-sys`) |
| 5 | Порог накладных расходов | **Скорость**: отдельный крейт `prof-fast` с минимальным проверенным `unsafe` для горячего пути (цель ≤ 10–15 нс/зона, уровень Tracy), тесты miri + loom; безопасный путь по умолчанию ≤ 25 нс |
| 6 | Где `prof-viewer` | В `egui-custom-mods` |
| 7 | Сжатие файлов | lz4 по умолчанию |
| 8 | Символизация | На стороне viewer-а |
| 9 | Докинг | **Свой крейт `egui-dock-lite`** на `egui-tabs` + `egui-window` (сплиты, вкладки, перетаскивание панелей между зонами, вынос в плавающее окно, сохранение раскладки). Докинг включается **явным флагом, по умолчанию выключен** (и глобально, и на уровне панели: панель может запретить докинг) |
| 10 | Выбор файла | `rfd` |
| 11 | Макросы | `profile_scope!` остаётся; короткие `scope!` / `frame_mark!` — как алиасы |

Совместимость: экспорт Chrome/Perfetto + адаптер `tracing`. Импорта puffin и вывода в сервер Tracy нет.

## 14. Итоги фазы 0 (23.09.2026) и долги для фазы 1

Сделано: ограниченные буферы потоков (`Arc<[AtomicU64]>`, пул ≤ 64 МиБ, `Gap` при потерях), хвост потока виден сразу и при выходе потока, глобальный интернер колсайтов, валидируемое спаривание (`mem::forget`/порядок drop), корректный inclusive при рекурсии, индексированный `Capture` (дорожки × глубины, двоичный поиск окна, `skip_until` для LOD, `generation()`, инкрементальная статистика истории, p50/p95/p99 с ошибкой ≤ 6,25 %), `retain` с сохранением self-времени, фича `enabled`, `#[profile]` (`prof-core-macros`, в т.ч. `async fn`), адаптер `tracing`, экспорт Chrome Trace, файл `.prof` (индекс + футер, читается без футера), фича `tsc`. Замеры: выключено 1,4 нс; зона 53 нс (`Instant`) / 17,9 нс (`tsc`, 1 поток), 35/67 нс на 8/32 потоках; запрос окна на 10 млн зон ≈ 3,8 мкс. `egui-prof`: `prof_view(ui, id, &Capture, &ProfConfig, &ProfTheme, &mut ProfState) -> ProfEvents`, виды на egui-tabs/vtable/vtree, LOD, полоса кадров, миникарта, графики/сообщения, `go_to_source`, AccessKit; мост `egui_theme_kit::widgets::prof_theme`.

### Расхождения с §3/§4 — закрыть в фазе 1 (закрыты, см. «Фаза 1 — итог»)
- Кольцо потока: сейчас очередь буферов по 60 КиБ из общего пула, а не SPSC-кольцо; при исчерпании бюджета новый поток может остаться без буфера (§4 требует гарантированный минимум).
- Нет фонового коллектора и трейта синков (`sync_into` синхронный, как `drain_now`).
- Кадрирование блоков: `len u32` перед блоком, индекс помечен старшим битом длины — зафиксировать в §3 или привести к §3.
- Номера служебных видов (Gap 0x61, DropReport 0x62, ThreadExit 0x63 …) и теги TLV заголовка выбраны реализацией — внести в §3 как нормативные.
- `Gap.open_depth`, флаги `ZoneEnd` (бит «незавершена»), флаг счётчика в `Plot` вместо `DefPlot` — внести в §3.
- Не заполняются: роль в `DefCallsite` (категория — отдельным полем), `os_tid` в `DefThread`, цвет/стек в сообщениях.
- Кадры и графики в файле — в системном потоке 0, а не в потоках ОС.
- Индекс файла — только блоки (нет индекса кадров/аннотаций).
- Не реализовано: lz4 (по §13 — по умолчанию), `ClockCalib`, `FrameStart/FrameEnd`, `ZoneText/Value/Color`, `Profiler::builder`.
- `tsc` не включена по умолчанию (по §4 — включена); отдельной фичи `chrome` нет.
- Нет loom-тестов (install/set_enabled/flush_gen, публикация буферов).

### Доработки, запрошенные в смежных крейтах
- prof-core: `Lane::duration_sum` (точная сумма слитых участков), `Capture::stats_for(location, range)` (число вызовов в подсказке), инкрементальный `CallTree` по всей истории — **сделано в фазе 1** (`Capture::history_tree_into`).
- egui-mods-core: `glyphs::atlas_probe` без аллокации; `NavigationHistory<A>` обобщённый по якорю; перенос `egui_prof::fmt` — только когда появится второй потребитель (правило AGENTS.md).
- egui-vtable / egui-vtree: внешняя маска строк вместо строки-фильтра.
- egui-tabs: `Debug` для `TabControl`; компактный «сегментный» стиль для переключателя видов; перевести egui-prof на `show_with_content`.
- egui-prof: вид «найти зону» (гистограмма `Capture::duration_histogram` готова); дерево вызовов и флейм-граф по всей истории, не только по окну; точность min/max графиков на плотных окнах (сейчас ≤ 16 точек на пиксель).

### Фаза 1 — итог (24.09.2026)

**Сделано** (закрыты все расхождения фазы 0 из списка выше):

- Кольцо потока — SPSC на `Box<[AtomicU64]>` (`prof_core::ring`, 256 КиБ),
  публикация `head` Release/Acquire, возврат места `tail`; бюджет
  (`ring::Budget`, 64 МиБ на кольца и бэклог синков) с **гарантированным
  минимумом** 32 КиБ — поток при исчерпании бюджета получает кольцо меньше,
  но никогда не остаётся без него. Потери — счётчик своего кольца (без
  общего атомика на горячем пути) + сырая запись `GAP`.
- Фоновый коллектор `prof-collector` (1 мс, адаптивно до 10 мс, без сна
  при плотном потоке) и `trait Sink` (`on_snapshot`/`on_close`): `Collector`
  (бэклог в бюджете, drop-oldest; `Capture` видит разрыв `seq`),
  `export::StreamRecorder` (файл), `ChannelSink`; преамбула определений для
  позднего синка; `Profiler::drain_now`/`shutdown`/`record_to_file`. Трейт
  готов для `ShmSink` (Фаза 4).
- Формат §3 нормативен: кадры `BLOCK`/`LZ4`/`INDEX` (`type u8, len u32`
  вместо старшего бита длины), номера служебных видов, теги TLV,
  `Gap.open_depth`, флаги `ZoneEnd`/`ZoneBeginEx`, `Plot` с флагом
  счётчика + `DefPlot`, `role` (+ `category`) в `DefCallsite`, `os_tid` в
  `DefThread`, цвет и слот callstack в `Message`, `ClockCalib`,
  `FrameStart`/`FrameEnd`, `ZoneText/Value/Color`, `Annotation`, `AppInfo`.
- Кадры и графики пишутся в поток своего потока ОС (и `save_capture`
  сохраняет их туда же).
- Файл: lz4 по умолчанию (фича `compress`, `lz4_flex` safe), сегменты
  ~256 КиБ, сброс раз в 100 мс; индекс — блоки, события кадров,
  аннотации пользователя; восстановление без футера (`export::file_index`).
  Проверено убийством живого процесса-писателя (`TerminateProcess`).
- Часы: `tsc` по умолчанию; TSC — только инвариантный (CPUID) и если
  `quanta` выбрала счётчик, иначе `Instant`; калибровка тиков — в
  заголовке и `ClockCalib` раз в секунду; калибровка накладных расходов
  (`calibrate_overhead` → `zone_pair_ns`).
- `Profiler::builder()`, фича `chrome` (по умолчанию).
- Запросы prof-core: `Lane::duration_sum` (точно, `O(64)`),
  `Capture::stats_for`, `Capture::history_tree_into` (дерево всей истории,
  инкрементально при приёме и удержании). `egui-prof` уже использует
  `duration_sum` в подсказке слитого участка.
- Проверки: golden-файлы `tests/golden/v1_{basic,lz4,no_footer}` + дампы
  `format::dump` (и перебор порчи каждого байта); proptest кодека, порчи
  файлов, потери блоков; loom (`tests/loom.rs`: публикация через оборот
  кольца, закрытие кольца, отсутствие перезаписи непрочитанного, бюджет) —
  мутационная проверка: `head` `Relaxed` ловится; cargo-fuzz
  (`prof-core/fuzz`: `decode_block`, `decode_stream`, `load_capture`) —
  фаззер нашёл OOM на мусорных id колсайтов (исправлено, регрессионный
  тест); стресс-приёмка 16 × 5 млн зон/с (`tests/stress.rs`).

**Замеры** (x86-64, Windows, release, `divan`; фаза 0 в скобках):

| Бенч | Фаза 1 | Фаза 0 | Порог §1.4 |
|---|---|---|---|
| выключено | 1,4–1,6 нс | 1,4 | ≤ 1 |
| зона, TSC, 1 поток | 16–18 нс | 17,9 | ≤ 25 (цель 20) |
| зона, TSC, 8 / 32 потока (медиана) | 26–32 / 34–36 нс | 35 / 67 | — |
| зона, `Instant`, 1 поток | 58 нс | 53 | ≤ 60 |
| зона с текстом ≤ 32 байт | 33–35 нс | — | ≤ 45 |
| plot / frame mark | 9,5 / 6,9 нс | — | ≤ 15 |
| зона + `ZoneValue` | 29 нс | — | — |
| перекодирование | 60–160 млн записей/с | — | — |
| запись файла, lz4 | 4–7 ГБ/с wire-блоков | — | — |
| запрос окна, 10 млн зон | ≈ 7 мкс | 3,8 мкс | ≤ 1 мс |
| ingest 10 млн зон | ≈ 1,1 с | — | ≤ 2 с (Фаза 2) |
| стресс 16 × 5 млн зон/с, 10 с | 80 млн зон/с записано; 70 % событий потеряно — все посчитаны (`записано + потеряно = попытано`) и отмечены 17 тыс. записей `Gap`; пик колец 4 МиБ из 64 МиБ | — | потери посчитаны и видны, память в бюджете |

**Оставшиеся расхождения и долги (Фаза 1b / 2):**

- Порог «выключено ≤ 1 нс» не достигнут (≈ 1,4–1,6 нс, как в фазе 0):
  загрузка флага + ветка + `Guard::disabled`; зона с TSC в пределах
  безопасного порога 25 нс, но цель 12–15 нс — дело `prof-fast`
  (TLS без `RefCell`/`try_with`, Фаза 1b).
- Коллектор один: при записи быстрее ~60–100 млн событий/с (16 потоков)
  он не успевает, потери — штатные (drop-newest, посчитаны). Параллельное
  перекодирование — позже.
- Per-callsite state (`On/Off/Sampled`), `min_zone_ns` и авто-mute (§4.6)
  не реализованы (Фаза 2, вместе с CONTROL из Фазы 4).
- `ClockCalib` пишется и хранится (`Capture::clock_calibration`), но
  перевод тик→нс пока линейный по заголовку; кусочно-линейное отображение —
  Фаза 2.
- `DefFrameSet` (бюджет набора), `DefString`, `DefCallstack`/стеки,
  блокировки, fibers — зарезервированы в формате, не пишутся.
- Сжатие shm-блоков — Фаза 4; без фичи `compress` сжатые файлы не
  читаются (сегменты считаются испорченными).
- Бэклог `Collector` выбрасывает при переполнении весь накопленный слив
  (drop-oldest целиком, а не поблочно) — просто и честно видно по `seq`.
- Фаззинг на Windows требует `clang_rt.asan_dynamic-x86_64.dll` в `PATH`
  (MSVC `bin/Hostx64/x64`); `--sanitizer none` на MSVC не линкуется.
- Loom покрывает кольцо и бюджет; флаги `ARMED`/`enabled` — `static` с
  `const`-инициализацией, loom их не моделирует (их протокол — одиночный
  Relaxed-флаг, гонки данных нет по построению).

### Фаза 2 — итог (24.09.2026)

**Сделано** (анализ — `prof_core::analysis`, правила — `prof_core::insights`,
CLI — крейт `prof-cli`, бинарь `prof`):

- **Кадры (§5.3):** `analyze_frames` — распределение (точные
  медиана/p90/p95/p99, σ, дрожание = σ разностей соседних кадров),
  гистограмма, худшие кадры, фризы (бюджет **или** `k ×` скользящая
  медиана **предыдущих** кадров, `k = 2`, окно 120) с виновниками:
  self-время колсайта в кадре минус его медиана по нормальным кадрам
  (кадры без колсайта — нули), инклюзивное время и вызовы рядом, порог
  2 % превышения кадра. Основа — `FrameTable` (разреженная таблица
  «колсайт × кадр», один проход по зонам; зона на границе кадров
  делится по пересечению, self — пропорционально).
- **Статистика (§5.2):** гистограмма колсайта — 16 подкорзин на октаву
  (ошибка ≤ 3.125 % < 4.5 %), `ScopeStats` + `p90_ns`, `stddev_ns`
  (точно, суммы в `u128`); любые квантили — `Capture::history_histogram`
  и точные `exact_percentiles`/`quantile_exact`; разрезы по потоку
  (`thread_stats`) и по кадру (`per_frame_stats`: вызовов/времени на кадр
  mean/max); загрузка потоков (`thread_usage`, §5.7 без `prof-sys`).
- **Find-zone (§5.8):** `find_zones` — колсайт / имя / подстрока имени или
  пути функции, фильтры поток/окно/длительность/текст; лог- и линейная
  гистограмма, группы поток/родитель/текст/колсайт, переходы
  `next_after`/`prev_before`, `longest`, выбор диапазона гистограммы.
  Открытые зоны — `Capture::open_zones` (Фаза 0) и `include_open`.
- **Накладные расходы (§5.4):** `overhead` — `count × zone_pair_ns`
  (калибровка из заголовка), доля от инклюзивного времени родителя (корни —
  от своего) и от занятого времени, метки «> 5 % родителя» и «среднее
  < 5 × цены пары». Потери — `data_loss` + журнал `Capture::gaps`.
- **Compare (§5.8):** ключ `(имя, файл, функция)`; метрика — время на
  кадр (есть кадры в обоих) или среднее на вызов; шум — bootstrap 200
  итераций по кадрам (детерминированное зерно от ключа; при
  `кадры × итерации > 8·10⁶` — аналитическая `sd/√n`) или ошибка Уэлча на
  вызов; значимо: `|Δ| > 3σ`, `|Δ| ≥ min_abs`, `|Δ| / min(base, new) ≥ rel`
  — симметрично (обмен захватов меняет регрессию на улучшение, property).
- **Insights (§6):** `Insight { kind, severity, title, detail, metric,
  threshold, evidence, incomplete }` — вместо `rule: &'static str` поле
  `kind: InsightKind` (`kind.id()` / `Insight::rule()` = id правила), плюс
  флаг `incomplete` (потери в захвате). `run_insights(capture, budgets,
  baseline)` из §6 называется `insights::run`; `run_rules` + `InsightCtx`
  (общий анализ считается один раз). Правила: `data.loss`,
  `overhead.profiler` (потерянные блоки, порча), `frame.hitch`,
  `frame.budget`, `zone.budget`, `zone.regression` (+ `zone.improvement`),
  `overhead.instrumentation`, `thread.idle_main`, `zone.noisy` (p99/p50);
  `thread.starved`, `lock.*`, `alloc.*` — резерв (бюджет задан → `Info`
  «не проверено»). Бюджет для несуществующего набора/колсайта — `Warn`.
- **`Budgets` (TOML):** схема §6 расширена: `[frame.<набор>]`
  `budget_ms/mean_ms/p95_ms/p99_ms/max_ms/hitch_k/max_hitches/max_hitch_pct`
  (`main` — главный набор), `[zone."<имя или путь функции>"]`
  `mean_us/p95_us/p99_us/max_us/per_frame_ms/calls_per_frame`,
  `[data] max_drop_pct`, `[regression] rel/min_abs_us/sigma/severity`,
  `[overhead] max_pct/parent_share_pct`, `[thread] max_idle_main_pct`,
  `[hygiene] noisy_*`, резерв `[alloc]`, `[lock."…"]`; неизвестные ключи —
  ошибка чтения. Фича `serde` у `prof-core`.
- **`prof` (§6):** `info`, `stats [--top] [--thread] [--sort] [--range]`,
  `hitches`, `find`, `diff [--fail-on-regression]`, `check --budgets
  [--baseline] [--format text|md|json|junit]`, `export-chrome` (и `export
  --chrome`); `--json` везде. Коды выхода: 0 / 1 (`Error`) / 2 (чтение,
  разбор, аргументы).
- `analysis::synth` — детерминированные синтетические захваты через
  настоящий wire-формат (тесты, бенчи, doc-примеры).

**Приёмка (§12 «Фаза 2»):**

| Критерий | Итог |
|---|---|
| ingest 10 млн зон ≤ 2 с | 0,86 с (`benches/analysis.rs`, из байт потока) |
| window query ≤ 1 мс | 0,47 мкс (окно 1 мс, 10 млн зон, все потоки и глубины) |
| `prof check` падает на нарушении бюджета и регрессии | да: `prof-cli/tests/cli.rs` (код 1, эталоны text/md/junit, JSON) |
| перцентили ≤ 4.5 % от точных (property) | ≤ 3.125 % по построению; proptest `histogram_percentiles_within_spec` |

**Замеры** (x86-64, Windows, release, `divan`; синтетика ≈ 1000 зон на
кадр, 3 потока):

| Бенч | 1 млн зон | 10 млн зон |
|---|---|---|
| приём потока (`ingest`) | 82 мс | 0,86 с |
| окно 1 мс | 0,31 мкс | 0,47 мкс |
| статистика окна кадра | 13 мкс | 14 мкс |
| статистика всей истории (инкрементальная) | 6 мкс | 6 мкс |
| статистика окна «всё» (проход по зонам) | 6,7 мс | 66 мс |
| кадры + фризы + виновники | 6,8 мс | 72 мс |
| таблица «колсайт × кадр» | 7,4 мс | 68 мс |
| загрузка потоков | 0,34 мкс | 0,43 мкс |
| find-zone: 96 % зон / 1 на кадр | 36 мс / 1,6 мс | 0,42 с / 17 мс |
| накладные расходы | 7 мкс | 7 мкс |
| сравнение двух захватов | 16 мс | 0,17 с |
| все правила с базой (`prof check`) | 21 мс | 0,21 с |

**Оставшиеся расхождения и долги:**

- Колоночный `Capture` и LOD-пирамида (§5.1) не сделаны: зона — 32 байта
  (массив структур, цель «≤ 32 байт/зону» выполнена), LOD — `skip_until`
  Фазы 0; пирамида нужна вьюеру (Фаза 3).
- Точные перцентили окна считаются синхронно; «в фоне с отменой и кэшем
  по (окно, фильтр)» — дело вьюера (Фаза 3), API готов.
- Группировка статистики «колсайт + текст» / «колсайт + родитель» — только
  в find-zone (`group_by`), не в таблице статистики.
- Кусочно-линейное тик→нс по `ClockCalib` — по-прежнему линейно.
- Бюджет набора кадров в потоке (`DefFrameSet`, `FrameSet::budget`) не
  пишется: бюджеты — только из `Budgets`/`FrameOptions`.
- `overhead.profiler`: CPU коллектора, байт/с, превышение бюджета памяти
  (plot-ы `prof.*` в системном потоке, §5.4) не пишутся — правило видит
  только потерянные блоки и порчу.
- `prof export --perfetto` нет (Фаза 8); `prof-cli` не зависит от
  `prof-symbols` (крейта ещё нет).
- Bootstrap — только для метрики «на кадр»; «на вызов» — ошибка Уэлча
  (эквивалентно bootstrap среднего, но дешевле).
- `thread.starved` (нужен `prof-sys`), `lock.*` (Фаза 5), `alloc.*`
  (`prof-alloc`) — зарезервированы.

### Фаза 1b — итог (24.09.2026)

**Сделано** (§13 п. 5, §4.6, долги «Фазы 1 — итог»):

- **`prof-fast`** — новый крейт-лист (без зависимостей) с минимальным
  проверенным `unsafe`: `tsc::now` (`rdtsc`), `ring::Producer` (запись в
  `Arc<[AtomicU64]>` по раскладке, проверенной один раз), `lane` (полоса
  потока в `thread_local!` на `UnsafeCell`: без `RefCell`, без списка
  привязок, без проверки состояния ключа TLS — у полосы нет деструктора,
  производителя при выходе потока забирает отдельный ключ-владелец).
  Всего **4 блока `unsafe`**, у каждого `// SAFETY:` (clippy
  `undocumented_unsafe_blocks` = deny, `unsafe_op_in_unsafe_fn` = deny),
  ни одной `unsafe fn` / `unsafe impl`. Горячий путь `zone_begin` /
  `zone_end` — функция-лист (флаг готовности, глубина, `rdtsc`, две записи,
  публикация головы), остальное — хвостовым вызовом в холодную функцию.
- **Переключение одной фичей**: `prof-core` фича `fast` (по умолчанию
  выкл.) — установленный профайлер пишет через полосу `prof-fast`
  (макросы и его методы; все записи потока — в одно кольцо). prof-core
  остаётся `forbid(unsafe_code)`: он отдаёт `prof-fast` память своего
  кольца, а кольцо, раскладка сырых записей (сверяется при компиляции),
  коллектор, `Transcoder` и поток — прежние. `fast_path(false)` — выключить
  в рантайме. Поток, писавший до `install`, переносит кольцо и глубину в
  полосу. Для этого память кольца стала одним `Arc<[AtomicU64]>` с
  управляющими словами в начале (голова и хвост на разных кэш-линиях) —
  §4.1 про `Box<[AtomicU64]>` читать с этой поправкой.
- **§4.6** (`prof_core::control`, работает на обоих путях):
  - состояние колсайта `On / Off / Sampled(N)` — таблица процесса по id,
    одна `Relaxed`-загрузка `u16` после id колсайта (отличие от эскиза
    «`AtomicU8` в `LocationSlot`»: состояние задаётся по id и по маске
    имени, ячейка колсайта может быть не `static`); маски имени
    (`*`, `?`) применяются и к будущим колсайтам — при интернировании;
    «выборка» прореживает только зоны (кадры и приросты счётчиков —
    нельзя), «выкл» глушит всё;
  - `min_zone_ns` — фильтр **при перекодировании** (не на записи):
    листовые зоны без приписок короче порога не попадают в поток, а
    учитываются агрегатом `FilteredZones {callsite, count, total, max}` в
    потоке своего потока ОС. Горячий путь стоит столько же (кольцо и потери
    те же), меньше поток, файл и `Capture`; время выброшенных листьев
    остаётся в self-времени родителя; начало зоны придерживается до
    следующей записи;
  - авто-приглушение `AutoMute` (выкл. по умолчанию): перепись колсайтов в
    коллекторе за окно (1 с), частота > `max_rate` (1 млн/с) и средняя <
    `max_mean_ns` (5 × `zone_pair_ns`) → выборка до `target_rate` (или
    «выкл»); `muted_callsites()`, `RecorderStats::muted_callsites`;
    закреплённые явным состоянием колсайты не трогаются;
  - режим «по требованию» (`on_demand`): запись идёт, только пока есть
    синк;
  - служебные записи (самоописывающий поток): `0x67 CallsiteState`
    `{tick u64 LE, callsite, state varint (0 вкл, 1 выкл, N ≥ 2 — 1/N),
    reason u8 (0 API, 1 правило, 2 авто, 3 снимок), [rate f64, mean_ns
    f64]}` в системном потоке; `0x68 FilteredZones {callsite, count,
    total_ticks, max_ticks}` в потоке потока ОС; `0x69 RecordingConfig
    {tick, min_zone_ns, flags (1 — по требованию, 2 — авто-приглушение),
    [max_rate, max_mean_ns f64, target_rate, off u8, window_ms]}` в
    системном потоке. Поздний синк получает в преамбуле текущие состояния
    и настройки. Разбор — `control::ControlRecord::decode`; в таблицу
    §3.4 не внесены (читатели видят их как `Record::Unknown`).
- **Выключенный путь** — одна загрузка и ветка на обоих путях: `drop`
  гарда встраивается и сворачивается (конец зоны безопасного пути вынесен
  из `drop`); у выключенного колсайта гард собирается из `Option<u16>` в
  регистрах.
- Проверки: `prof-fast` — модульные тесты (паника в зоне и в `with`,
  повторный вход, поздний деструктор TLS, выход потока закрывает кольцо),
  стресс со сменой потоков (`tests/churn.rs`), **miri** (`cargo +nightly
  miri test -p prof-fast` — весь `unsafe`, TSC под miri заменён запасными
  часами), **loom** (`prof-fast/tests/loom.rs`: производитель против
  потребителя с протоколом prof-core; мутация `head` → `Relaxed`
  ловится); prof-core — `tests/control.rs`, `tests/fast.rs` (256 потоков
  приходят и уходят при работающем коллекторе: ни одной потери, каждый
  поток закрыт `ThreadExit`, кольца освобождены), оба и с фичей `fast`, и
  без; loom-тесты кольца на новой раскладке.

**Замеры** (i7-11700, Windows, release, `divan`, медианы трёх тихих
прогонов; «безопасный» — prof-core без фичи `fast`):

| Бенч | `fast` | безопасный | Фаза 1 | Порог |
|---|---|---|---|---|
| выключено | < 0,01 нс | < 0,01 нс | 1,4–1,6 нс | ≤ 1 нс |
| зона, TSC, 1 поток | **12,7–13,9 нс** | 17–18 нс | 16–18 нс | ≤ 10–15 (`fast`), ≤ 25 |
| зона, TSC, 8 / 32 потока | 21–23 / 21–24 нс | 19–32 / 32–34 нс | 26–32 / 34–36 нс | — |
| пара `prof-fast` без prof-core | 12,3–14 нс | — | — | — |
| пол: два `rdtsc` | 11,1–12,3 нс | | | |
| зона с текстом ≤ 32 байт, 1 поток | 39–43 нс | 31–32 нс | 33–35 нс | ≤ 45 |
| зона + `ZoneValue` | 23–25 нс | 26–29 нс | 29 нс | — |
| plot / frame mark | 8,6–9,8 / 7,5–8,6 нс | 8,6–9,8 / 7,1–7,6 нс | 9,5 / 6,9 нс | ≤ 15 |

**Оставшиеся расхождения и долги:**

- Служебные записи §4.6 не разбирает `Capture` (Фаза 2/3 — владельцы
  `capture`, `insights`, `egui-prof`): вьюер пока не показывает
  приглушённые колсайты и `FilteredZones`; `zone.noisy` в insights может
  брать их отсюда. Управление с вьюера (CONTROL) — Фаза 4.
- Зона с текстом на быстром пути дороже безопасного (39–43 против
  31–32 нс; порог 45 соблюдён): текст форматируется в буфер потока
  (`Display` работает, пока полоса помечена занятой), потом запись
  целиком кладётся одним обращением; безопасный путь форматирует прямо в
  кольцо под `RefCell`. Кандидат на доработку — резерв в кольце и запись
  слов без повторных обращений к TLS (нужен ещё один `unsafe`-доступ).
- Отметка кадра на быстром пути на ≈ 0,5–1 нс медленнее безопасного
  (маршрутизация через профайлер); графики — вровень.
- На 8/32 потоках медианы шумят (коллектор один, часть замеров идёт по
  пути потери); `scope_enabled_arg` на 8 потоках иногда теряет события
  (коллектор не успевает перекодировать текст).
- Фильтр `min_zone_ns` не экономит горячий путь (по построению); фильтр
  на записи потребовал бы откладывать публикацию начала зоны.
- Состояние колсайта — общее для процесса (как интернер); авто-приглушение
  одного профайлера действует на все.
- `prof-fast` на не-x86-64 работает на часах вызывающего (`Clock::Func`,
  медленный путь).

### Фаза 3 — ход (24.09.2026)

**Сделано:**

- Служебные записи §4.6 разбирает `Capture` (долг «Фазы 1b — итог»):
  действующее состояние колсайтов, журнал смен, агрегаты `FilteredZones`,
  последние `RecordingConfig`; `save_capture` сохраняет их; правило
  `data.restricted`; `prof info` → строка `recording`.
  Решения: снимок (`reason = Snapshot`) — знание, не событие: в журнал не
  идёт и диапазон истории не расширяет; `FilteredZones` — счётчик приёма
  (как `Integrity`), удержание его не вычитает — у агрегата нет времени
  отдельных зон.

- Панель `egui-prof` показывает ограничения записи (сводка, строки
  статистики, подсказка зоны).
- **LOD-пирамида §5.1** (`capture/lod.rs`, `Lane::lod_runs`): отличие от
  эскиза — участки уровня строятся по правилу «короткая зона (`< 2W`) и
  промежуток `< W`», длинная зона — отдельный участок; растущий участок
  не хранится (конец и число зон выводятся из последней зоны глубины),
  поэтому приём платит одну проверку на плотных данных. Доминирующего
  колсайта в участке нет (пачка рисуется цветом `bar_merged`, как
  раньше). Уровни, где участков > 1/16 зон, снимаются.
- **Кусочное хранилище** (`capture/chunked.rs`): зоны и узлы глубины —
  куски по 4096 в очереди, `Lane::zones` → вид `Zones`. Вместо
  «колоночного `Capture`» §5.1: зона остаётся 32-байтной структурой
  (цель ≤ 32 байт/зону выполнена), а память и удержание решены
  хранилищем.
- Замеры (`egui-prof/tests/perf.rs`, release, i7-11700; шум машины
  большой — сравнение только чередованием):

| Сценарий | До | После | Цель §8.4 |
|---|---|---|---|
| таймлайн, 10,8 млн зон, 16 занятых потоков, вся история, 1080p | 7–16 мс | 0,52 мс | ≤ 4 мс |
| то же, прокрутка окна 1 % | 2,2–2,6 мс | 0,51 мс | ≤ 4 мс |
| таймлайн, 10 млн зон в одном потоке, вся история | 1,9 мс | 0,05 мс | ≤ 4 мс |
| память истории | 61–63 Б/зону | 36–38 Б/зону | ≤ 40 |
| живой приём + удержание, 8 млн зон, 180 тыс. зон/кадр | 38 мс (удержание ≈ 20) | 14 мс (удержание ≈ 1,7) | приём ≤ 2 мс в UI-потоке |
| приём 10 млн зон | 0,82–1,05 с | 0,88–0,97 с | ≤ 2 с |

- **Приём вне UI-потока** — `LiveCollector` (`src/live.rs`): поток
  `prof-ingest`, порции ≤ 0,5 мс под `RwLock`, читатель пропускается
  вперёд, удержание шагами по ~5 000 зон. Сквозной замер (8 потоков пишут
  на пределе, ≈ 10 млн зон/с; панель 1080p): кадр медиана 1,25 мс, худший
  5,5–8 мс, 61 кадр/с; было (приём в `Collector::update`) — 38 мс.
  Отличие от §8.1: вместо `trait CaptureSource` — два владельца истории
  (`Collector` — синхронный, `LiveCollector` — фоновый) и `&Capture` в
  виде; источник shm (фаза 4) ляжет тем же `LiveCollector`-подобным
  приёмником.

- **Снимок истории за микросекунды**: полные куски — `Arc<[T]>`,
  `Capture::clone` = 0,7–4,6 мс на 10 млн зон. Тяжёлый анализ вьюера
  (insights 0,4 с, compare 0,37 с, find 0,56 с на 10 млн) — в фоновом
  потоке `egui-prof-jobs` на снимке.
- **Виды панели** «Выводы», «Найти зону», «Сравнение» (база — файл или
  текущая история одной кнопкой), контекстное меню «найти все
  экземпляры» и управление записью колсайта (для живых данных процесса).

**Осталось в фазе 3:** граф вызовов на `egui-graph`; долги панели (§14
выше). Дальше — фаза 4 (`prof-shm` + `prof-viewer`).
