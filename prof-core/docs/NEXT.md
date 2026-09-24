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

## Осталось (порядок запуска)

1. **Фаза 3 — `egui-prof` на полную** (egui-custom-mods): ~~разбор служебных записей §4.6 (0x67–0x69) в `Capture`~~ (сделано, SPEC §14 «Фаза 3 — ход»; осталось показать в панели); LOD-пирамида для 10 млн зон; вид insights (из `prof_core::insights`), «найти зону» (`analysis::find_zones`), сравнение записей (`analysis::compare`), управление колсайтами из UI, граф вызовов на `egui-graph`; долги панели — §14.
2. **`prof-shm`** (useful-lib, новый крейт; можно параллельно с фазой 3): Dispatch-сервер во viewer, продюсер-клиент; только `try_send` + `free_space().max_payload()`, блок ≤ 60 КиБ = одно сообщение; `on_disconnect_reason(PeerDied)`; преамбула определений + `Gap` после переподключения; история 30 с — §7.
3. **`prof-viewer`** (egui-custom-mods, после фазы 3): приложение на `egui-dock-lite` + `egui-prof`; подключение к процессу через `prof-shm`, открыть/сохранить (`rfd`), вкладки записей, сравнение.
4. **Фаза 5** — блокировки (обёртки lockable), стеки вызовов, символизация на стороне viewer, просмотр исходника.
5. **Фаза 6** — `prof-alloc` (GlobalAlloc: события, утечки, пики, churn по зонам).
6. **Фаза 7** — `prof-sys` на `windows-sys` (ETW: сэмплинг CPU, переключения контекста).

## Как продолжить агенту

- Прочитать `SPEC.md` §12–§14 и этот файл; проверки: в useful-lib — `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`; в egui-custom-mods — `bash scripts/check.sh`.
- Правила egui-custom-mods — `AGENTS.md` (тесты через `egui-test-rig`, `sanitize`, темы через мосты theme-kit, README + CHANGELOG в каждом крейте).
- Известные долги — SPEC §14 («Фаза 1 — итог», «Фаза 1b — итог», «Фаза 2 — итог»).
