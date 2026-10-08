# Парное измерение message storage / ownership, 2026-10-08

## Эталон и метод

A: неизменный pre-split useful-lib в
`E:/egui-prof-c-experiments/legacy-text/useful-lib`. SHA256 baseline lane.rs:
`DD50D5BDFC100554C7519A656EBF0C7C5C1A9197B477B02B68CB63307F64CA87`.
B: текущий изолированный E useful-lib. Одинаковый Rust1.99, release profile,
32 одинаковые third-party dependency версии и один host. Сборки обеих программ
успешны. Driver и CSV находятся вне репозиториев:
`E:/egui-prof-c-experiments/message-paired/{legacy,candidate,results}`.

Для каждого fixture сначала отдельный warmup A/B, затем процессы A→B→B→A.
По2 измеренных процесса на вариант: это диагностический пилот, без confidence
interval и без универсального заключения о скорости. Другие Cargo/CPU pilots
на время измерения приостановлены. Таблица — медиана per-process медиан фаз,
миллисекунды. В каждом процессе16 lanes, первоначально100000 сообщений,
32 обновления по128 сообщений, удержание предыдущего полного Capture; B также
удерживает предыдущий принятый MessageSnapshot во время записи. Регулярное
retention и явный cutoff75% исходной истории вызывают high-dead compaction.

Вне timers проверяются число сообщений, текст, время, location/level/color/stack,
thread name, revision, стабильный MessageRef и sorted row ordering. После
adversarial retention и следующего ingest снова проверяются count/content.
Все24 процесса (включая warmup) завершились успешно. Размер MsgRow proxy по
фактическому compiler layout24 байта в обоих вариантах, несмотря на u32/usize
индекс; предполагаемые32 байта у candidate не подтвердились.

## Writer и публикация

В ячейках A→B, миллисекунды.

| Fixture (message / zone args) | Initial ingest | Update128messages | Full snapshot | High-dead retention | Следующий ingest |
|---|---:|---:|---:|---:|---:|
| 256B / 0 | 34.64→32.46 | .0927→.0957 | .0172→.0201 | 2.692→2.738 | .0410→.0591 |
| 256B / 2304B | 163.07→146.29 | .2015→.1941 | .0211→.0161 | 33.542→28.791 | .1801→.1236 |
| 16B / 0 | 19.91→18.92 | .0680→.0717 | .0128→.0411 | 1.433→1.407 | .0265→.0287 |
| 4096B / 0 | 190.68→184.79 | .1863→.1707 | .0180→.0352 | 17.671→18.382 | .0967→.0973 |

Update medians изменились на -8…+6%; в этом fixture явного большого writer
регресса нет. Но малые snapshot/drop фазы показывают относительный разброс или
добавочный overhead (например12.8→41.1µs). Эти фазы не объявляются одинаковыми,
а2 process repeats недостаточны для сильного статистического ранжирования.
Цена initial ingest, compaction и количества уникальных collsites/depths — разные
измерения: fixture содержит только2 collsites и не заменяет100k-unique/deep пилот.

## Индекс, сохранение текста и владение

| Fixture | Legacy full-Capture index sort/drop A | Тот же proxy B | MessageSnapshot index sort/drop B |
|---|---:|---:|---:|
| 256B / 0 | 5.471 | 5.961 | 6.252 |
| 256B / 2304B | 6.447 | 5.106 | 5.128 |
| 16B / 0 | 3.283 | 3.323 | 3.493 |
| 4096B / 0 | 3.324 | 3.248 | 3.420 |

Старый proxy действительно держит полный Capture плюс row-index. Отдельная
owned-string projection — другой кандидат, НЕ прежняя production реализация;
её большая цена не является old→new ускорением. Внутри процесса фазы идут в
фиксированном порядке old→copy→COW, поэтому эта таблица exploratory: cache/order
могут влиять. Нет10x claim; выигрыш typed projection доказан прежде всего
закрытием unrelated ownership (Weak-тест), а не ускорением обычного sort.

Оценочный peak текущей модели A/B:33.44/33.44MiB (256B),
267.65/268.65MiB (mixed zoneargs),10.27/10.27MiB (16B),416.08/416.08MiB (4096B).
Это Capture.memory() estimate, без RSS/allocator overhead/старых внешних snapshots;
+~1MiB mixed fixture отражает раздельные страницы, не полный RAM budget.

## Границы

Driver использует BlockWriter→Capture напрямую: он не измеряет OS transport,
native file load, UI paint/filter/scheduler,100 tabs, source reset или destruction
последнего большого message owner на UI.64KiB payload не запускался: один encoded Message с65536-byte text уже превышает
60KiB producer frame budget. Его модельное принятие напрямую Capture нельзя
выдать за валидный producer path; decoder refusal тоже не является ускорением.
Недорогой отдельный followup — один model-only run65536/0/256 с exact-count
проверкой и max encoded-block diagnostics. Для валидного near-max сценария
нужно вычесть весь encoded overhead из60KiB. Такой followup остаётся непроверенным
доменом, без64KiB performance claim. Пилот не доказывает отсутствие
allocator OOM и не устанавливает hard RSS cap.

LiveCapture публикует Shared через snapshot на ingest worker. Own Capture после
raw load/direct ingest остаётся отдельным clone-доменом: Acc/depth copies могут
быть дорогими. LocationSnapshot pin во время холодной normalization отдельно
может вызывать COW всех owned strings у producer; это не покрыто данным message
fixture. Соответствующие ownership и publication ограничения сохраняются.

Also: сохранить typed message projection и отдельно измерять последние-владельцы
и metadata mutation | Frame change: оценивать end-to-end владение/запись/индекс,
а не выдавать медленный copying-кандидат за старую production реализацию.
