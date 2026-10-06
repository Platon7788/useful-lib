# Аудит proc_enum / drv_enum — 2026-10-06

## Что было начато

До аудита рабочее дерево содержало рефакторинг двух перечислителей:
переименование core.rs → enumerator.rs и ntsys.rs → nt.rs, resolver 3,
выравнивание NT-буферов, API *_into, ротацию prev/spare_prev, раздельные
serde features, проверки границ и x86/x64 target gates. Четыре rename
были подготовлены в Git index; остальная реализация не была закоммичена.
Незакоммиченность не означала отсутствие реализации: x64 happy-path уже
работал. Ниже перечислены именно подтверждённые недоработки.

## Найдено и исправлено

| Узел | Проблема | Итог |
|---|---|---|
| Парсеры NT | Обрезанный заголовок/хвост принимался за успешное завершение | MalformedBuffer, без публикации частичного снимка |
| Процессы | Некорректное имя UTF-16 подменялось System; дубликаты PID затирали prev | Проверки диапазона, длины, выравнивания и уникальности |
| PID reuse | HANDLE для bitness мог принадлежать уже новому процессу | ProcessTimes сверяется с create_time снимка |
| Bitness delta | Unknown не перепроверялся для неизменного процесса | Повторный probe и upsert при 0 → 32/64 |
| x86 | Native 32-bit трактовался как 64-bit; ABI драйвера документировался как 184 bytes | Native/WoW64 probe, строгий размер RPMI = 284 |
| Драйверная delta | Не учитывались путь, размер, load index, значение имени сервиса | Сравнение всех полей DriverInfo |
| Ключи драйверов | Неверное смещение давало полный путь вместо basename; дубликаты могли затирать состояние | Ошибка вместо неверного ключа |
| SCM | Probe errors игнорировались; ERROR_MORE_DATA не продолжал список | Один запрос на страницу, resume handle, bounded iteration |
| SCM строки | Нулевой терминатор искался неограниченным raw-pointer walk | Проверка адреса и терминатора внутри текущей страницы |
| Unicode SCM | split_at(len - 4) мог попасть внутрь UTF-8 символа | Проверка get и ASCII-суффикса без паники |
| SCM сбой | Временный отказ скрывался и стирал известное обогащение | last_scm_error; известные данные сохраняются для прежнего модуля |
| Привилегия | Ненулевой AdjustTokenPrivileges считался успехом при NOT_ALL_ASSIGNED | GetLastError читается до CloseHandle и учитывается |
| Выделения | Два новых process scratch Vec каждый tick; декодирование/ключи driver каждый tick | Scratch, ASCII Cow, cached lowercase keys, Arc путей, cleanup без HashSet |
| Буферный cap | Удвоение выше cap отвергало запрос, который ещё помещался | Heuristic growth ограничен cap; действительное превышение остаётся ошибкой |
| Stub targets | NotSupported создавал Windows buffers и вызывал dead_code warnings | Нулевой размер enumerator, без NT-зависимостей/буферов |
| Совместимость | Удалялся публичный модуль core | Совместимый alias без deprecation warnings |
| Тестовые данные | repr(C) целиком копировался как u8, включая padding | Поля записываются отдельно безопасными byte operations |
| Live tests | Требовали неизменности внешнего списка процессов/драйверов | Детерминированные unit regressions и live consistency checks |
| Документация | Zero-alloc drivers, >99% SCM match, ~5× hash без измерений | Фактические гарантии, ограничения, README/MIGRATION/CHANGELOG |

Снимок до аудита сохранён в локальном .git/codex-enumerator-audit-before.
В коммит входят исходный рефакторинг, исправления и resolver 3; исходники
syscalls-rust и xshm этим аудитом не менялись.

## Измерения

Windows x64, Rust 1.99.0, release, общий тестовый allocator поверх System;
30 warm-up ticks, затем 120 вызовов *_delta_into. До — сохранённое рабочее
дерево перед аудитом, после — исправленная реализация. Измерялись все Rust
alloc/realloc вызовы текущего однопоточного harness, включая SCM и cleanup.

| Вызов | Allocations median до → после | Время median до → после | p95 после |
|---|---|---|---|
| Process delta_into | 2 → 0 | 4642 → 3254 мкс | 4095 мкс |
| Driver delta_into | 1485 → 496 | 13086 → 9287 мкс | 11742 мкс |

Время зависит от ОС, фоновой нагрузки и изменения живого списка; это
наблюдение конкретного запуска, а не обещание коэффициента ускорения.
Cold start, новые записи, увеличение capacity и SCM продолжают выделять
память. Драйверный hot path не объявляется zero-alloc. У процессов новые
или изменившиеся данные также могут потребовать выделений.

## Проверки

- Windows x64: Clippy всех targets с `-D warnings`, unit/integration tests и
  компилируемые doctests двух крейтов прошли с all/default/no-default features.
- Windows i686: те же три режима Clippy и тестов реально выполнены под WoW64;
  проверены 32-битный ABI и bitness текущего процесса. Это не native 32-bit OS.
- Windows ARM64 и Linux x86_64: Clippy всех targets с `-D warnings` прошёл
  во всех трёх режимах; проверены сборка stub API и интеграционных тестов.
  Исполнение тестов на этих платформах не проводилось.
- Строгий rustdoc двух крейтов с all features и `cargo fmt --all --check` прошли.
- Весь useful-lib workspace дополнительно прошёл Clippy всех targets/features
  с `-D warnings`, включая профайлер и потребителей обновлённого resolver 3.
  Полная тестовая матрица остальных, неизменённых крейтов уже прошла при
  предыдущем обновлении зависимостей; повторно запускались тесты перечислителей.
- Моды не используют proc_enum/drv_enum; их исходники в этом аудите не менялись.
  Предыдущий полный `bash scripts/check.sh` модов завершился успешно.

Логи сохранены локально в `.git/audit-last-native.log`,
`.git/audit-last-i686.log`, `.git/audit-last-stubs.log` и
`.git/audit-workspace-integration.log`. Последний native прогон завершил все
проверки кода и rustdoc, после чего fmt нашёл один отступ комментария;
отступ исправлен, отдельный финальный fmt check прошёл.

После проверок выполнен `cargo clean` основного workspace, cross-target и
двух release-замеров: удалены 9160 файлов, примерно 1.33 GiB артефактов.
Исходный снимок, harness и логи внутри `.git` сохранены.

## Границы контракта

- SCM join остаётся service-name/basename эвристикой, без QueryServiceConfig
  для каждой службы. Неоднозначный ключ даёт отсутствие match; не гарантируется
  точная идентификация binary path. None/Running — fallback недоступных данных.
- NT enumeration и SCM snapshot не атомарны между собой. При SCM ошибке
  известные метаданные отмечаются ошибкой через last_scm_error и могут устареть.
- new() сохраняет прежнюю попытку включить SeDebugPrivilege в process token.
  NT policy/ограничения токена могут приводить к нулевым адресам или ошибке.
- Windows x86/x64 используют NT-stubs; ARM64/Linux предоставляют NotSupported.
  Cross compilation не доказывает runtime на другом железе.

## Источники ABI/API

- [EnumServicesStatusExW](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-enumservicesstatusexw): paging, 256 KiB и resume handle.
- [AdjustTokenPrivileges](https://learn.microsoft.com/en-us/windows/win32/api/securitybaseapi/nf-securitybaseapi-adjusttokenprivileges): результат BOOL и GetLastError.
- [PHNT ntpsapi.h](https://github.com/winsiderss/systeminformer/blob/master/phnt/include/ntpsapi.h): ProcessTimes = 4 и KERNEL_USER_TIMES.

Воспроизведение текущего замера: создать отдельный scratch package (edition
2024, собственный [workspace]) с path dependencies proc_enum и drv_enum,
default-features = false; поместить docs/measure-enumerators.rs в src/main.rs
и выполнить cargo run --release. Исходный локальный harness и результаты
хранятся в .git/measure-audit и .git/audit-measure-*.log. Состояние «до» —
сохранённые незакоммиченные исходники, а не предыдущий чистый HEAD.
