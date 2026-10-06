# Changelog

## Не выпущено

### Зависимости (2026-10-06)

- Минимальная версия Rust — 1.99; toolchain workspace закреплён на 1.99.0.
- Прямые зависимости и dev-зависимости приведены к последним стабильным
  версиям; совместимые транзитивные обновлены в Cargo.lock.


### Rust 1.99 (2026-10-06)

- Минимальная версия Rust — 1.99; устаревший Atomic::fetch_update заменён
  на Atomic::try_update с прежними порядками памяти и обработкой результата.

### Аудит фазы 5b (26.09.2026)

- Паники разборщиков (`pdb2` на испорченном PDB) ловятся
  (`catch_unwind`) при открытии модуля и в каждом поиске — модуль
  `Failed(Format "parser panicked")`, остальные работают
  (`SymbolStats::panics`); `in_flight` сервиса — RAII-гардом.
  Требуется `panic = "unwind"`.
- Потоки TPI/IPI проверяются до разбора (найдено фаззингом): цикл
  областей `LF_FUNC_ID` переполнял стек в `pdb-addr2line`; заголовок,
  объявляющий записей больше, чем помещается в поток, заставлял `pdb2`
  выделять сотни мегабайт. Цена — около +15 мс (release) на открытие PDB в 77 МБ.
- Обобщённые имена из PDB нормализуются (`Vec<u8,Global> >` →
  `Vec<u8, Global>`).
- Свой `pdb2::Source` (`LimitedSource`): кусок за пределами файла, поток
  больше файла, сумма сверх `SymbolConfig::pdb_read_limit` (авто 4 × файл
  + 64 МиБ) — ошибка, а не выделение объявленного размера.
- Пути из данных (запись, CodeView, `.gnu_debuglink`, имя PDB) — до
  обращения к ФС: сетевые только с `SymbolConfig::allow_network_paths`
  (по умолчанию `false`), устройства — никогда; `SymbolError::PathRejected`.
- Идентичность сборки из записи (`prof_core::ModuleIdentity`,
  `ModuleInfo::identity` / `with_identity`): найденные PE/ELF сверяются с
  ней (`SymbolError::BuildMismatch`), PDB без образа ищется по GUID/age
  записи; ключ модуля символизатора включает идентичность.
- Сверка файлов символов по размеру/времени (на промахе, не чаще раза в
  секунду), `Symbolizer::reload_changed()`: пересобранный PDB
  перечитывается, кадры старой сборки не отдаются.
- LRU контекстов модулей по памяти (`SymbolConfig::modules_bytes`, 1 ГиБ;
  `SymbolStats::modules_bytes`, `evictions`, `reloads`).
- `SymbolService`: пул 2–4 потоков (`with_workers`), очередь по модулям
  (поиск адреса O(1), модуль у одного потока, первыми — свежие видимые
  адреса открытых модулей), видимые, не запрошенные снова за 2 события, —
  в фон (`ServiceStats::demoted`, `workers`); `Drop` не блокирует —
  потоки отсоединены и выходят по флагу, проверяемому перед каждым
  адресом.
- Служебные кадры профайлера: `is_internal_function`, `trim_internal`,
  `internal_inline_prefix`, `LabelStyle::hide_internal` (по умолчанию
  `true`), `LabelStyle::DEFAULT`.
- Rust-имена MSVC-вида из PDB (`impl$3`, `closure$0`, `ref$<…>`,
  `tuple$<…>`, `enum2$<…>`, `dyn$<…>`…) — в Rust-вид.
- Зависимость `lru` убрана (не использовалась); dev: `stats_alloc`.
- Тесты: `tests/fuzz_pdb.rs` (2000 мутаций, сид `0x5EED_0F5B_A0D1`,
  детерминированная паника, MSF 2 ГиБ, заголовки TPI/IPI на 2^31 записей,
  пересборка, LRU, `Drop` < 50 мс, инструмент `replay`; исследовательские
  прогоны — `FUZZ_SEED`, `FUZZ_ITERS`, `FUZZ_MAX_ALLOC`),
  идентичность в `tests/resolve.rs`, пути, очередь, имена.

### Фаза 5b, этап B — стеки зон и сообщений

- Тест `tests/zone_stacks.rs`: стеки зон и сообщений (фича `callstack`
  prof-core, те же `DefModule` / `DefCallstack`, что у выделений)
  символизируются `CaptureSymbols` / `resolve_callstack` после
  сохранения и загрузки `.prof` — первый кадр — функция с макросом
  (имя, файл, строка), и в `--profile release-pdb`. Код крейта не
  менялся; dev-зависимость prof-core — с фичей `callstack`.

### Фаза 5b, этап A — символизация стеков (26.09.2026)

- Новый крейт (`forbid(unsafe_code)`): `Symbolizer` — адрес модуля →
  `Frame` (функция без хеша и аргументов, модуль, смещение, смещение от
  начала функции, файл, строка, столбец DWARF, встроенные функции от
  самой внутренней, точность `Lines` / `Function` / `Export`).
- PE: CodeView (GUID + age, путь PDB) → PDB по абсолютному пути из
  модуля, рядом с модулем, в каталогах (`name.pdb` и раскладка symbol
  store `name.pdb/GUIDAGE/name.pdb`), в локальном кэше; проверка GUID/age
  (`PdbMismatch`), размера образа модуля (`ModuleMismatch`), поиск самого
  модуля по имени в каталогах символов. Запасной путь — экспорт PE с
  пометкой `[export]`.
- DWARF (ELF, Mach-O + dSYM, PE с DWARF) через `addr2line::Loader`,
  отдельная отладочная информация по build-id и `.gnu_debuglink`, таблица
  символов как запасной путь.
- Кэш: модуль открывается один раз, потоки PDB разбираются по требованию;
  результаты по адресу — 64 шарда, CLOCK, лимит байт (`cache_bytes`,
  64 МиБ); кэш модулей потока; интернирование строк на модуль.
- `SymbolService`: фоновый поток, ждущий запросов на условной переменной
  (в простое — ни одного пробуждения), пачки ≤ 64 адресов, видимые —
  первыми, колбэк `ReadyEvent`, отмена, `wait_idle`, статистика.
- Интеграция с `prof-core` без обратной зависимости: `CaptureSymbols`
  (синхронно) и `ServiceNames` (через сервис) — `FrameNames` для
  `write_frame_label`, `StackTree`, `callstack_text_with`;
  `resolve_callstack`, `preload_capture`, `capture_modules`.
- Конфигурация: `SymbolConfig` (каталоги, кэш, флаги поиска, лимит
  кэша), разбор синтаксиса `_NT_SYMBOL_PATH` (`with_symbol_path`,
  `with_env`) — по умолчанию только локальные каталоги.
- Фича `symbol-server` (`ureq`): загрузка PDB в кэш только при явном
  списке серверов.
- Профиль `release-pdb` воркспейса (release + PDB) — приёмка на
  оптимизированной сборке; тесты `resolve`, `leak`, `server`, бенч
  `symbolize`, пример `big_pdb`.
