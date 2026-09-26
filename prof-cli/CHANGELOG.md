# Changelog

## Не выпущено

### Освобождения без выделения

- Строка памяти: «N free(s) without an allocation after start» (аномалии,
  `unknown_frees`) отдельно от «N free(s) of blocks allocated before
  start» (`pre_start_frees`, не ошибка); в `--json` — ключ
  `pre_start_frees`.

### Аудит фазы 6

- Итоги утечек — по всем группам (`MemoryReport::leak_groups_total`,
  `leak_bytes_total`, `leak_count_total`): строка памяти «N leak
  group(s) (X)» и заголовок таблицы «live at end (top K of N groups, X in
  M blocks)» больше не занижены усечением до 64 групп; в `--json` —
  ключи `leak_groups_total`, `leak_bytes_total`, `leak_count_total`,
  `lost`, `lost_frees`.
- Строка памяти: блоки «судьба неизвестна из-за потерь» и
  «освобождения после потери» (потери транспорта).
- `alloc.churn` — по потоку кадров, `alloc.leak` на выходе ниже
  `leak_min_bytes` — `Info` (README).

### Фаза 6 — учёт памяти

- `prof info` / `prof stats`: строка памяти (выделения, освобождения,
  прирост, живое на конец, пик, пулы, группы утечек) и таблицы «память по
  зонам», «живое на конец» (стеки `модуль+смещение`), «пулы» — только если
  в записи есть учёт памяти; `stats` — за окно `--range`. `--json` —
  объект `memory`.
- `prof check`: правила `alloc.churn` и `alloc.leak` с бюджетами `[alloc]
  per_frame_max, bytes_per_frame_max, leak_frames, leak_min_bytes,
  live_at_exit_max_bytes`; доказательство `Evidence::Callstack` в
  text/md/json/junit. «Резерв» у `alloc.*` снят.
- Снимки `info_memory`, `stats_memory`, `check_memory`, тесты бюджетов.

### Финальный аудит 25.09.2026

- Определение `hold_total_ns` в сводке блокировок исправлено: сумма
  удержаний по экземплярам (как в `lock_report` по имени) — код так и
  считал, комментарий говорил иное.
- Ожидания, идущие в момент снимка (взаимоблокировка, поток стоит на
  блокировке), входят в суммы ожидания и видны в топе.

### Аудит фаз 3–5a

- `prof info` / `prof stats`: блокировки `prof_core::sync` — только если
  они есть в захвате (в окне `--range` для `stats`): строка-итог
  (экземпляры и имена, захваты и разделяемые, конкуренция, суммарное и
  максимальное ожидание и удержание, удержания с потерянным концом) и
  таблица первых блокировок по ожиданию (`info` — 5, `stats` — `--top`) с
  самым «дорогим» местом захвата; в `--json` — объект `locks` (итоги и
  `top` с местами, ждавшими и держателями). Расчёт —
  `analysis::lock_report` по имени. Эталоны `info_locks` / `stats_locks`.

### Фаза 3

- `prof info`: строка `recording` (порог `min_zone_ns`, «по требованию»,
  авто-приглушение, число выключенных / прореженных колсайтов, зоны,
  выброшенные фильтром) — только если производитель что-то ограничивал;
  в `--json` — объект `recording` (с каждым ограниченным колсайтом).
- `prof check`: новое правило `data.restricted` (`Info`; в JUnit — ещё
  один testcase).

### Фаза 2 — первый выпуск (SPEC §6, §12 «Фаза 2»)

- Бинарь `prof` (clap derive): `info`, `stats`, `hitches`, `find`, `diff`,
  `check`, `export-chrome` (и форма SPEC `export --chrome`). Таблицы для
  людей (ASCII-единицы), `--json` везде; `check` — ещё `--format md`
  (комментарий к PR) и `junit` (CI).
- `prof check` — все встроенные правила `prof_core::insights` с бюджетами
  TOML (`prof_core::insights::Budgets`, `deny_unknown_fields`: опечатка в
  ключе — ошибка чтения) и базовым захватом (`--baseline`). Коды выхода:
  0 — нет `Error`, 1 — есть `Error`, 2 — не прочитан захват/база/бюджеты
  или неверные аргументы.
- `prof diff --fail-on-regression` — код 1 при значимой регрессии.
- `prof stats --range A..B` (мс от начала захвата), `--thread`, `--sort`,
  колонка «вызовов на кадр».
- `prof hitches` — распределение кадров, фризы (бюджет или
  `k × скользящая медиана`), виновники с превышением над типичным
  self-временем.
- `prof find` — «найти зону»: точная сводка, лог-гистограмма, группы
  (поток / родитель / текст / колсайт), самые долгие экземпляры.
- Закрытый конвейер (`prof stats … | head`) не считается ошибкой.
- Тесты: эталонные текстовые выводы (`tests/snapshots`, обновление —
  `UPDATE_SNAPSHOTS=1`), коды выхода `check`/`diff`/ошибок чтения, разбор
  всех JSON-выводов, экспорт Chrome. Захваты — детерминированные
  синтетические (`prof_core::analysis::synth`).
