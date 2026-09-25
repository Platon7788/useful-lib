# Профайлер — что дальше (передача работы, 24.09.2026)

Цель (решение пользователя): `prof-core` + `egui-prof` — полная замена puffin + Tracy.
Нормативный документ — [`SPEC.md`](SPEC.md): формат §3, запись §4, анализ §5, insights §6,
транспорт xshm §7 (+ §7.8 — фактический API xshm 0.8), UI §8–9, тесты §11, дорожная карта §12,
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

- `Capture`: служебные записи §4.6; LOD-пирамида (`Lane::lod_runs`); кусочное хранилище (`Zones`, `ChunkedVec`, `Arc`-куски → `Capture::clone` за мс); `memory()`; удержание с гистерезисом.
- `LiveCapture` / `LiveCollector`: приём в потоке, публикация снимков (RCU), всё по событиям; фоновый коллектор паркуется без записи.
- `egui-prof`: ограничения записи в панели; таймлайн по пирамиде; виды «Выводы», «Найти зону», «Сравнение» (фоновые задачи на снимках); управление колсайтами из меню; событийная перерисовка.
- `prof-shm` (новый крейт): продюсер (маяк xshm, история, `try_send`) и сервер (сессии с `LiveCapture`, команды).
- xshm 0.9: `Beacon` (событийное обнаружение сервера).
- `prof-viewer` (egui-custom-mods): вкладки сессий и файлов, `rfd`, темы, проверочный снимок окна.
- Фаза 5a — блокировки: `prof_core::sync::{Mutex, RwLock}`, записи `Lock*` (§3.4), `Capture::locks`, `analysis::lock_report`, правила `lock.hotspot` / `lock.long_hold`; в `egui-prof` — вид «Блокировки» и полоса ожиданий в заголовке дорожки.
- Замеры и решения — SPEC §14 «Фаза 3 — ход»; README крейтов.

## Осталось (порядок запуска)

1. **Фаза 3, хвост**: граф вызовов на `egui-graph`; долги панели §14 (дерево вызовов по всей истории, точность графиков на плотных окнах).
2. **Фаза 5b** — стеки вызовов (фича `callstack`, `DefModule` / `DefCallstack`), символизация на стороне вьюера (`prof-symbols`: PDB / DWARF), просмотр исходника. Блокировки (5a) — готовы; возможное развитие — обёртки `Condvar` / `parking_lot`.
3. **Фаза 6** — `prof-alloc` (GlobalAlloc: события, утечки, пики, churn по зонам, вид Memory).
4. **Фаза 7** — `prof-sys` на `windows-sys` (ETW: сэмплинг CPU, переключения контекста).
5. `prof-viewer`: докинг на `egui-dock-lite`, сохранение раскладки, `RESYNC`/`PARAM_SET` протокола.

## Как продолжить агенту

- Прочитать `SPEC.md` §12–§14 и этот файл; проверки: в useful-lib — `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`; в egui-custom-mods — `bash scripts/check.sh`.
- Правила egui-custom-mods — `AGENTS.md` (тесты через `egui-test-rig`, `sanitize`, темы через мосты theme-kit, README + CHANGELOG в каждом крейте).
- Известные долги — SPEC §14 («Фаза 1 — итог», «Фаза 1b — итог», «Фаза 2 — итог»).
