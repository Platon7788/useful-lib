# Исправления data plane профайлера, 2026-10-08

Работа выполнена только в `E:/egui-prof-c-worktrees/useful-lib`;
оригинальные репозитории D: не изменялись. Изменения не коммитились.

## Реализовано

- DP01: текущие tracing-поля по индексу, ограниченное форматирование
  UTF-8 вместо журнала `record()`; отдельные состояния каждого ProfLayer.
- DP02: независимые TLS layer/span ключи; sentinel выключенного
  рекурсивного входа не закрывает внешний. Detached ZoneToken стал
  линейным RAII-владельцем исходного профайлера, !Send/!Copy/!Clone.
- Renamed proc dependency: `proc-macro-crate` разрешает Cargo alias;
  отдельный consumer компилирует sync/async/arg/callstack пути.
- DATA framing: валидный префикс сохраняется, повреждённый хвост и
  отвергнутые inbox-бюджетом блоки явно сообщают неполноту; такой слив
  не считается целым. Перегрузка не объявляется повреждением формата.
- Loss-only вход публикует модель и вызывает on_change. Ошибки wire
  записей внутри system/ignored потоков тоже пробуждают UI: O(1)
  сравнение Integrity до/после pump, без уведомлений на каждые clock/defs.
- Save→reload сохраняет все семь итогов Integrity (седьмой text_storage_losses добавлен во второй волне) через нетаймированную
  запись 0x6A после событий; max не удваивает реконструированные итоги.
  Saturating счётчики защищают от u64::MAX в недоверенном файле.
- Общий `export::write_atomic`: create_new своего staging-файла,
  ограниченный retry коллизий, sync/закрытие handle/rename, очистка
  только собственного пути. CLI Chrome export использует этот контракт.
- `load_capture_with` с явным LoadLimits, прогрессом и отменой между
  блоками; ошибки не возвращают частичную модель для подмены предыдущей.
- `Lane::messages_revision()` меняется на append/retention, новая дорожка
  после clear получает новую эпоху; неизменённый snapshot сохраняет ключ.

## Проверка

Негативные тесты сначала воспроизвели исходные дефекты, затем стали green:
двойной tracing layer паниковал, поля копились, disabled recursive exit
закрывал внешний вход, токены работали через неправильного владельца,
writer обрезал прежний файл, tail/overflow теряли уведомление, renamed
macro не компилировался, save/reload терял четыре класса integrity.
Дополнительные RED: forged u64::MAX давал overflow panic; malformed
system record менял модель без UI callback (timeout).

Полная матрица prof-core после format/persistence/ownership исправлений:
all-features 374 pass, default 355 pass, no-default 347 pass;
каждая 0 fail, 7 ignored, 28 test-result секций с doctests. После
последующего минимального integrity-delta wake исправления отдельно
проверены все 14 live unit tests, включая pause/quiet ignored-stream,
и строгий clippy всех четырёх изменённых крейтов. Матрица до этого
последнего патча не выдаётся за повторную полную матрицу после него.

Дополнительно: SHM 16 pass; integrity roundtrip 5 pass; renamed
consumer 1 pass; CLI 14 integration + 1 symbols pass; rustdoc четырёх
крейтов с `-D warnings` и core doctests (!Send compile_fail) green.
`git diff --check` чист. Cargo target был около 5 GiB перед полным
добавлением feature-профилей; очистка/удаление не выполнялись.

Парный диагностический замер debug-пути: 21 000 зон, 33 дорожки,
179 354 входных байт; восемь чередующихся загрузок каждым способом:
legacy 770.3 ms суммарно, policy 757.8 ms, ratio 0.984. Это шумовой
паритет данного сценария, не ускорение и не production performance
гарантия. Измерение — ignored тест paired_load_policy_timing.

Логи лежат вне репозитория в E:/prof-*-c-*.log. Финальная workspace
проверка egui выполняется владельцем общей очереди Cargo.

## Ограничения, которые нельзя скрыть

DP03 не закрыт общим RAM cap: см. RESOURCE-POLICY.md. Сохраняются живые
allocations, metadata, внешние snapshots, независимые frame/plot/message
политики и минимальный per-thread ring overcommit. Тихое удаление этих
объектов разрушило бы references/alloc-free семантику.

LoadLimits ограничивает вход и существующую оценку модели, не RSS:
metadata strings/allocator/input/другие captures вне оценки; один
header/block/finalization может выйти за лимит до проверки. Проверка
memory() между блоками стоит O(threads × depths + sets); worst-case
импорт требует дальнейшего точного инкрементального учёта и замера.

Отмена кооперативная; один decode-блок и finalization не прерываются.
write_atomic не даёт path-lock или power-loss транзакцию директории;
успешные конкурентные записи используют last-successful-rename-wins.
CLI legacy loading оставлен неограниченным; bounded API включён явно
потребителем. Старые читатели пропускают 0x6A, но не умеют показать её
сохранённые агрегаты. Два самостоятельно изменённых клона одной истории
требуют отдельной source identity в кэше, а не только messages_revision.


## Дополнительная волна ownership/metadata/text

Добавлены точный locations_revision + replacement marker, definitions-only Arc
snapshot, message-only COW snapshot с отдельной message TextArena, сохранение
text availability и седьмого text_storage_losses через native optional tails.
Missing/known-empty/absent/partial разделены; refused append сохраняет предыдущий
аргумент, staged compaction сохраняет обе старые арены при отказе второго этапа.
Weak исходной Lane освобождается при живом message-only снимке. Физические spans
не являются междорожечными handles. Новое API должно быть включено в индексе UI;
полный Capture clone по прежнему контракту всё ещё удерживает полную историю.

Meaningful RED: MESSAGE unknownstatus99 раньше принимался без ошибки; projection
удерживала 32000 чужих zone-text bytes; definitions key оставался тем же после
append; metadata-only same-length replacement не будил live UI. Новые controlled
regressions проверяют исправленные пути, повторный native roundtrip и вторую
compaction failure. Итоговые команды/числа текущей волны фиксируются после полного
feature matrix, не заимствуются из предшествующего GREEN.

Ограничения: allocator OOM не обработан, page namespace не RAM cap, retained message
pages и running fullCapture snapshot имеют стоимость; скорость определяется парным
пилотом, а не видом контейнера. Legacy Collector callback до ingest не может доказать
точный remote metadata delta; evented путь LiveCapture и его source identity проверяются
отдельно. Old readers сохраняют event fields/time, но не видят новые text statuses/counter.

## Стабильные сообщения и точное metadata wake

`MessageRef` содержит thread/lane identity epoch и ordinal, а не timestamp.
Prefix retention двигает base; compaction сохраняет его. Clear и overflow ordinal
меняют epoch. MessageSnapshot сохраняет refs, но ссылка на вытесненное сообщение
в текущем Capture возвращает None. Независимые изменяемые clone branches всё ещё
требуют отдельного source identity.

Локальный первый intern сохраняет thread provenance единожды в registry. Snapshot
получает согласованную Arc-пару locations/origins; Weak pointer guard отвергает
публично заменённую таблицу даже при прежней длине. Wire/file origins неизвестны:
сам stream0 не доказывает selfprofiling. Только локальная доказанная provenance
или references всех новых определений в текущих ignored records позволяют quiet.
Placeholder replacement всегда публикуется. Отдельные local Def→Zone сливы не
создают feedback; новые чужие или недоказанные определения будят потребителя.
Стоимость редкого proof O(newdefs + ignored wire bytes), а integrity/names/control
revision сравниваются O(1).

Исходный real LiveCollector zero-wake oracle зависел от общего process registry:
параллельные тесты добавляют реальные чужие definitions, для которых wake обязателен.
Zero assertion сохранён в контролируемом LiveSource с раздельными Def/Zone и
точной local provenance; real Collector integration сохраняет проверки доставки
ignored данных и уведомления чужого потока. Это исправление тестового входа,
а не подавление чужой metadata. Focused live19 GREEN; окончательная матрица после
интеграции UI ещё требуется.

## Проверка второй волны (промежуточный gate)

Одна команда с `-p prof-core -p prof-shm -p prof-cli -p prof-core-macros`:

| CLI flags | passed | failed | ignored | suites |
|---|---:|---:|---:|---:|
| `--all-features` | 452 | 0 | 8 | 38 |
| default | 446 | 0 | 8 | 38 |
| `--no-default-features` | 446 | 0 | 8 | 38 |

Это **combined package matrix**, а не доказательство чистого минимального
prof-core: Cargo унифицирует dependency/dev-dependency features других выбранных
пакетов (prof-shm включает defaults, CLI compress/chrome/serde). Отдельная команда
`cargo test -p prof-core` в каждом feature mode выполнена отдельно ниже.
Точная история находится в `E:/prof-core-resource-matrix-{all,default,none}.log`.

Strict Clippy всех четырёх пакетов `--all-targets --all-features -- -D warnings`
и rustdoc `--all-features --no-deps`, `RUSTDOCFLAGS=-D warnings` прошли.
В матрицу входят identity (разные payload/stack/color при одинаковом timestamp),
transactional compaction, availability/7-counter roundtrip, live provenance и
CONTROL idle/paused actual-vs-duplicate NaN bits. Unfiltered LiveCapture сохраняет
старый контракт «любой непустой слив значим»; duplicate-quiet oracle относится
к self-thread filtered режиму. Нельзя обещать quiet для всех пользователей.

Парное baseline/candidate release измерение выполнено; точные результаты и границы
интерпретации записаны в [MESSAGE-PAIRED-2026-10-08.md](MESSAGE-PAIRED-2026-10-08.md). Приготовленный
внешний driver проверяет content/count/order до timing, держит предыдущие модели
и содержит high-dead compaction фазу. Его результаты не являются native producer
или UI benchmark; >60КиБ payload — synthetic model stress, не валидный transport
frame. Универсальный speedup не доказан; hard RSS/allocator OOM гарантий нет.


## Standalone prof-core gate после второй волны

Команды `cargo test -p prof-core --all-features`, `cargo test -p prof-core`,
`cargo test -p prof-core --no-default-features` завершились успешно отдельно от
SHM/CLI. Логи: `E:/prof-core-standalone-{all,default,none}.log`.

| Режим | passed | failed | ignored | suites |
|---|---:|---:|---:|---:|
| all | 402 | 0 | 7 | 28 |
| default | 383 | 0 | 7 | 28 |
| no-default | 375 | 0 | 7 | 28 |

Фактический `cargo tree -p prof-core --no-default-features -e features -i prof-core`
показывает только корень prof-core без включённых features; dev dependencies
других выбранных workspace packages в эту команду не входят. Дополнительно
`cargo doc -p prof-core --all-features --no-deps` с `RUSTDOCFLAGS=-D warnings`
прошла после исправления документации Own/Shared clone-доменов.
Общий egui workspace gate и дальнейшая интеграция потребителя — отдельные проверки.
