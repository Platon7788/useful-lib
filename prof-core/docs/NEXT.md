# Профайлер — открытые пункты (13.10.2026)

Цель (решение пользователя): `prof-core` + `egui-prof` — полная замена puffin + Tracy.
Нормативный документ — [`SPEC.md`](SPEC.md): формат §3, запись §4, анализ §5, insights §6,
транспорт xshm §7 (+ §7.9 — фактическая реализация транспорта (xshm 0.10, `Beacon`)), UI §8–9, тесты §11, дорожная карта §12,
**решения пользователя §13 (обязательны)**, итоги фаз и долги §14.
Ресурсные границы — [`RESOURCE-POLICY.md`](RESOURCE-POLICY.md); протокол prof-shm — `prof-shm/PROTOCOL.md`;
контракт xshm 0.10 для C/C++ — `../xshm/INTEROP.md`.

## Осталось

1. **Граф вызовов** на `egui-graph` (фаза 3, хвост).
2. **Фаза 7** — `prof-sys` на `windows-sys` (ETW: сэмплинг CPU, переключения контекста).
3. `prof-viewer`: докинг на `egui-docking`, сохранение раскладки.
4. **RV-F4, открытая часть:** приём событий памяти ≈ 0,4–2 мкс/событие (рычаги — SPEC §14 «RV-F4»:
   объединить индексы `Touched` и живого множества; конвейер разбора); `CollectorStats`
   в панели (сейчас панель судит по `Integrity`).
5. **Scoped remote control** — `[ ]` реализовывать только отдельным согласованным opt-in контрактом:
   [SCOPED-CONTROL.md](SCOPED-CONTROL.md). Текущий CONTROL постоянен; семантика runtime не менялась.
6. **Следы замера message storage** (SPEC §14 «Типизированная проекция сообщений»), всё — непроверено:
   - model-only прогон 65536/0/256 с проверкой точного числа и диагностикой max encoded-block
     (сообщение с текстом 64 КиБ не помещается в кадр продюсера 60 КиБ — валидный near-max сценарий
     требует вычесть весь encoded overhead из 60 КиБ; без заявок о скорости);
   - замер последнего владельца большого message-снимка и мутации metadata при живом снимке;
   - цена клона Own-`Capture` после raw load (копии накопителей/глубин).

## Как продолжить агенту

- Прочитать `SPEC.md` §12–§14 и этот файл; проверки: в useful-lib — `cargo fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, `cargo test --workspace --all-features`; в egui-custom-mods — `bash scripts/check.sh`.
- Правила egui-custom-mods — `AGENTS.md` (тесты через `egui-test-rig`, `sanitize`, темы через мосты theme-kit, README + CHANGELOG в каждом крейте).
- Открытые долги — SPEC §14 (последние разделы) и `RESOURCE-POLICY.md`.
