# Changelog

## Не выпущено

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
