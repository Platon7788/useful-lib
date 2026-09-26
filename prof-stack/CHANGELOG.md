# Changelog

## Не выпущено

### Аудит фазы 5b (26.09.2026)

- **Идентичность сборки модуля.** `ModuleInfo::identity` и
  `Definition::Module::identity` — `ModuleIdentity { Unknown, Pdb { guid,
  age }, BuildId(Arc<[u8]>) }`: `module_of` читает запись CodeView `RSDS`
  каталога отладки **загруженного образа** (не файла на диске) — чтения
  только в `[0, SizeOfImage)`, в заголовках и секциях с
  `IMAGE_SCN_MEM_READ`, модуль закреплён `LdrAddRefDll` (`sys::Image`,
  один `unsafe` — копия проверенного диапазона). Модули журнала
  различаются и по идентичности. Тест `tests/modules.rs`: GUID/age из
  памяти совпадают с записью `RSDS` в файле тестового exe, у системных
  DLL стека идентичность есть.

### Фаза 5b, этап B — стеки зон, сообщений и ожиданий (26.09.2026)

Первый выпуск. Раскрутчик, таблица стеков и журнал определений вынесены
из `prof-alloc` в общий крейт-лист: стеки выделений (`prof-alloc`) и
стеки зон, сообщений и ожиданий блокировок (`prof-core`, фича
`callstack`) дедуплицируются одной таблицей процесса — один стек, один
id, одно определение `DefCallstack`, откуда бы его ни захватили.

- `capture(skip, out)` / `capture_os(skip, out)` — адреса возврата
  потока (своя раскрутка x86-64 с кэшем рецептов, откат и AArch64 —
  `RtlCaptureStackBackTrace`); `function_start`, `module_of`,
  `watch_modules`, `module_generation`, `SUPPORTED`, `MAX_FRAMES` (62).
- `StackTable` (`table()`, `table_if_ready()`): `intern`, `read`, `len`,
  `is_empty`, `frames_used`, `dropped`, `abandoned`; пределы
  `MAX_STACKS` (2^17) и `MAX_STACK_FRAMES` (255).
- `definitions(from, emit)` и `Definition` — журнал определений для
  коллектора (модули раньше стеков, позиция на потребителя, брошенные
  записи — через `GIVE_UP`).
- `stats()` → `Stats`.
- Перенесено из `prof-alloc` без изменения поведения: `src/unwind.rs`,
  таблица и журнал (`src/table.rs`, бывший `stacks.rs` без калибровки —
  она осталась в `prof-alloc`), вызовы ОС (`src/sys.rs` без имени потока),
  loom-модель таблицы, тесты `unwind.rs` / `unwind_images.rs` (через
  скрытый `__test`). Комментарии `SAFETY` сверены: их обоснования от
  вызывающего не зависят; документация модуля вызовов ОС дополнена —
  захват зовут и хук аллокатора, и холодный путь записи зон.
- Бенч `benches/capture.rs`: своя раскрутка против ОС, захват +
  дедупликация, глубины 12 и 32.
