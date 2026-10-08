# Профайлер — что дальше (передача работы, 24.09.2026)

## Интеграция C (2026-10-08)

По поручению пользователя проверенная реализация `fbaf184` перенесена
fast-forward в D: `master` согласованно с egui-custom-mods `645a650`.
Оба master отправлены в origin. Временные worktree удалены; исходники пилотов,
CSV и логи сохранены в соседнем egui-custom-mods:
`egui-prof/docs/validation/profiler-c-20261008/evidence.zip`.
Ограничения реализации и совместимость — `MESSAGE-PAIRED-2026-10-08.md`,
`RESOURCE-POLICY-2026-10-08.md` и отчёт миграции соседнего egui-prof.

Цель (решение пользователя): `prof-core` + `egui-prof` — полная замена puffin + Tracy.
Нормативный документ — [`SPEC.md`](SPEC.md): формат §3, запись §4, анализ §5, insights §6,
транспорт xshm §7 (+ §7.9 — фактическая реализация транспорта (xshm 0.9, `Beacon`)), UI §8–9, тесты §11, дорожная карта §12,
**решения пользователя §13 (обязательны)**, итоги фаз и долги §14.

## Готово (всё в `master`)

| Фаза | Где | Итог |
|---|---|---|
| 0–1 | `prof-core` | кольца потоков, фоновый коллектор + `Sink`, формат v1 (lz4, индекс, чтение без футера), `Capture` с окнами/LOD-запросами, экспорт Chrome, `tracing`, `#[profile]` |
| 1b | `prof-fast`, `prof-core::control` | быстрый путь ≈13 нс/зона, выключено < 0,01 нс; колсайты вкл/выкл/выборка, `min_zone_ns`, автоприглушение, запись по требованию |
| 2 | `prof-core::{analysis,insights}`, `prof-cli` | фризы с виновниками, сравнение записей, накладные расходы, insights; CLI `prof info/stats/hitches/find/diff/check/export-chrome` |
| транспорт | `xshm` 0.8 | `try_send`/`free_space`/`wait_for_space`, смерть пира за 1–4 мс (`DisconnectReason::PeerDied`) |
| панель (база) | `egui-custom-mods/egui-prof` | таймлайн/флейм/статистика/дерево/сообщения, полоса кадров, миникарта, мост `prof_theme` |
| докинг | `egui-custom-mods/egui-dock-lite` | для `prof-viewer`; флаг `docking_enabled`, по умолчанию выключен |

## Сделано в фазах 3–4 (25.09.2026, ветки `feat/prof-phase3` в useful-lib и egui-custom-mods, xshm `feat/beacon`)

- `Capture`: служебные записи §4.6; LOD-пирамида (`Lane::lod_runs`); кусочное хранилище (`Zones`, `ChunkedVec`, `Arc`-куски и дорожки → снимок `Capture::snapshot` за мкс); `memory()`; удержание с гистерезисом.
- `LiveCapture` / `LiveCollector`: приём в потоке, публикация снимков (RCU), всё по событиям; фоновый коллектор паркуется без записи.
- `egui-prof`: ограничения записи в панели; таймлайн по пирамиде; виды «Выводы», «Найти зону», «Сравнение» (фоновые задачи на снимках); управление колсайтами из меню; событийная перерисовка.
- `prof-shm` (новый крейт): продюсер (маяк xshm, история, `try_send`) и сервер (сессии с `LiveCapture`, команды).
- xshm 0.9: `Beacon` (событийное обнаружение сервера).
- `prof-viewer` (egui-custom-mods): вкладки сессий и файлов, `rfd`, темы, проверочный снимок окна.
- Фаза 5a — блокировки: `prof_core::sync::{Mutex, RwLock}`, записи `Lock*` (§3.4), `Capture::locks`, `analysis::lock_report`, правила `lock.hotspot` / `lock.long_hold`; в `egui-prof` — вид «Блокировки» и полоса ожиданий в заголовке дорожки.
- Аудит 25.09.2026 (пять ревью, все находки закрыты; долги — SPEC §14 «Аудит фаз 3–5a»). Протокол prof-shm — `prof-shm/PROTOCOL.md`; контракт xshm 0.9 для C/C++ — `../xshm/INTEROP.md`.
- Замеры и решения — SPEC §14 «Фаза 3 — ход», «Фаза 4 — итог», «Фаза 5a — итог»; README крейтов.

## Фаза 6 — учёт памяти, ядро (26.09.2026, ветка `feat/prof-alloc` в useful-lib и egui-custom-mods, в master не слита)

- Формат 1.2: `MemAlloc`/`MemFree`/`MemRealloc`/`MemSampleMark` (`0x80–0x83`), `DefModule`/`DefCallstack`, роль `Pool`; записи расширений не двигают цепочку `dt` (SPEC §3.1, §3.4).
- `prof_core::mem` (без `unsafe`): включение, семплинг по байтам, тихие потоки, вход хука, пулы (`pool!`, `scope`, ручной учёт), источники определений.
- `prof-alloc` (новый крейт, `unsafe` только здесь): `ProfAlloc<A: GlobalAlloc>`, стеки (своя раскрутка x86-64 с кэшем, откат — ntdll), модули; ≈ 13–18 нс на записанное выделение, ≈ 115–140 нс со стеком глубины 12.
- `Capture::mem()` (живое множество, ряды по пулам с пиком, приписка к зонам, эпохи, целостность), `analysis::memory_report` (утечки по стекам, churn, рост без возврата), правила `alloc.churn` / `alloc.leak`, `prof info/stats/check`, `prof-shm` (`DEFS` со стеками и модулями).
- Этап 2 (UI): вид «Память» в `egui-prof` (сводка, зоны, утечки со стеками, churn по кадрам, размеры, пулы, переходы), дорожки памяти на таймлайне `O(пикселей)`, панель и поток анализа не пишут себя в учёт (`mem::quiet`, `mem::register_internal_thread`), мост темы, `prof-viewer` для сессий и файлов; ядро — `envelope_into`, `MemoryQuery::by_callsite`, «тихое» интернирование колсайтов.
- Итог, замеры, ограничения — SPEC §14 «Фаза 6 — итог».

## Осталось (порядок запуска)

1. **Фаза 3, хвост**: граф вызовов на `egui-graph`; долги панели §14 (дерево вызовов по всей истории, точность графиков на плотных окнах).
2. **Фаза 5b** — этап A готов (26.09.2026, ветка `feat/prof-symbols`): крейт `prof-symbols` (PDB / DWARF / экспорт, кэш, фоновый `SymbolService`, адаптеры `FrameNames`), `prof info/stats --symbols`; API для вида Callstack/Source (этап C) — SPEC §14 «Фаза 5b, этап A». Этап B готов (26.09.2026, та же ветка): крейт `prof-stack` (раскрутчик и таблица стеков процесса, общие с `prof-alloc`), фича `callstack` prof-core — стеки зон по колсайту (`profile_scope!("…", callstack)`, `#[profile(callstack)]`, `set_callsite_stack*`), сообщений от уровня и ожиданий блокировок (`CallstackConfig`), чтение `Capture::zone_callstack` / `MessageEvent::callstack` / `LockWaitSpan::callstack`, горячие стеки `analysis::{zone_stacks, message_stacks, lock_wait_stacks}`, PROTOCOL §3.6 / §13 — SPEC §14 «Фаза 5b — ход, этап B». Этап C готов (26.09.2026, та же ветка, egui-custom-mods): символы в UI (`egui_prof::ProfSymbols` — фоновый `SymbolService` с событием «готовы», без таймеров), имена функций во всех видах со стеками, вид «Стек / Исходник» (кадры со встроенными, горячие стеки колсайта / сообщений / ожиданий в фоне, исходник с подсветкой, счётчиками и переотображением путей, `SourceJump`), `prof-viewer` — символы по умолчанию, статус модулей, «Пути символов…», команда IDE — SPEC §14 «Фаза 5b — этап C». Осталось — слить `feat/prof-symbols` в `master` (useful-lib и egui-custom-mods). Блокировки (5a) — готовы (включая `Condvar`, SPEC §5.5); возможное развитие — обёртки `parking_lot`.
3. **Фаза 6 — слить `feat/prof-alloc` в master** (useful-lib и egui-custom-mods; делает координатор). Вид «Память» в `egui-prof` готов (этап 2: вид, дорожки памяти, самопрофилирование, тема, демо `--alloc`, PROTOCOL §3.5) — SPEC §14 «Фаза 6 — итог». Аудит фазы 6 (26.09.2026): досчёт отчёта при живой записи (`MemoryReportCache`), рост без возврата после перезапуска учёта, итоги утечек до усечения, «неизвестно из-за потерь»; паритет с Tracy — дерево стеков выделений (top-down / bottom-up) и список отдельных выделений в виде «Память» (SPEC §5.6, §8.2, §14 «Аудит фазы 6: анализ памяти…»). Символы в стеках — фаза 5b (`FrameNames` — точка подключения резолвера).
4. **Фаза 7** — `prof-sys` на `windows-sys` (ETW: сэмплинг CPU, переключения контекста).
5. `prof-viewer`: докинг на `egui-dock-lite`, сохранение раскладки.
6. Долги аудита — открытых нет. Закрыто финальным аудитом (25.09.2026, SPEC §14 «Финальный аудит»): коллектор и `Collector::update` спят без таймера (ворота сна `prof_core::gate` + асимметричный барьер `prof_fast::barrier`, loom), `with_collector` в `egui-prof` — событийный, самопрофилирование кадра UI не крутит перерисовку, сброс файла перед сном, аренда коллектора переживает `stop_collector`, рекурсия `on_change`, идущие ожидания блокировок (взаимоблокировка видна), удержания без деградации среза, загрузка `.prof` с одним проходом уточнения, точный представитель полосы ожиданий, снимок `O(1)` по очереди кусков, `prof_fast::lane::bind`. Ранее: xshm Multi-client без таймаутов, выход потока с полосой `prof-fast`, снимок истории без `O(n)` копий, блокировки в `prof info`/`stats`, `lost_end` в `.prof`, `ThreadExit` на паузе.

## Как продолжить агенту

- Прочитать `SPEC.md` §12–§14 и этот файл; проверки: в useful-lib — `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`; в egui-custom-mods — `bash scripts/check.sh`.
- Правила egui-custom-mods — `AGENTS.md` (тесты через `egui-test-rig`, `sanitize`, темы через мосты theme-kit, README + CHANGELOG в каждом крейте).
- Известные долги — SPEC §14 («Фаза 1 — итог», «Фаза 1b — итог», «Фаза 2 — итог»).


## Аудит 2026-10-08: опциональный scoped remote control

- [ ] Реализовывать только отдельным согласованным opt-in контрактом:
  [SCOPED-CONTROL.md](SCOPED-CONTROL.md). Текущий legacy CONTROL постоянен;
  документация уточнена, семантика runtime не менялась.
