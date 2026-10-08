# Будущий opt-in scoped recording control

Статус: pending, не реализовано. Legacy CONTROL намеренно постоянен:
немедленные setter-команды остаются после отключения. Аудит не обнаружил
нарушения обещанного rollback-контракта, потому что такого контракта нет.

## Reframing решения

Цель — не «вернуть прежнее bool», а сохранить право приложения на его
политику записи при временном внешнем управлении. Равноценные значения
не означают прежнего владельца. Причины отказа от getter/compare/set:
гонка между проверкой и setter; ABA; изменения pin/mute и stack_pinned;
общая таблица колсайтов у нескольких профайлеров; out-of-order закрытие
пересекающихся удалённых сессий может воскресить уже окончившийся override.

В этой волне выбрана документированная persistent семантика. Альтернатива
для дальнейшей реализации — отдельная opt-in атомарная аренда/overlay;
она не должна молча менять действия нынешнего протокола и интеграторов.

## Обязательные свойства будущей реализации

1. Base application policy и активные remote overlays различимы.
   Локальная запись, включая same-value и A→B→A, меняет ownership revision;
   завершение устаревшей аренды не перезаписывает эту запись.
2. Снимок prior policy включает state/stack и pin/mute/stack_pinned
   семантику. Восстановление одного значения без политики недостаточно.
3. Изменение/условное восстановление выполняются под существующими
   control/install/settings locks или через равноценный атомарный контракт.
   Горячий путь записи событий не получает новый mutex/lookup.
4. Две producer/viewer аренды на одном профайлере/колсайте поддерживают
   закрытие в любом порядке. Нельзя восстановить override уже закрытой
   нижней аренды; правила изменения base локальным приложением явные.
5. State и stack независимы там, где приложение пишет только одно поле.
   Enabled использует requested state, а не effective on-demand gate;
   sink attach/detach не должен ошибочно захватить право на requested bool.
   MinZoneNs не должен перезаписать другие поля настроек.
6. BYE, crash/disconnect, failed connect, reconnect, producer shutdown
   и Drop завершают только принадлежащие им lease tokens ровно один раз.
   Нельзя отпускать блокировки с тяжёлым Drop или делать сетевой вызов
   под core control mutex. Нативный shutdown остаётся без detached thread.
7. Scoped режим согласуется capability/версией протокола явным opt-in.
   Неподдерживающий peer не выдаётся за scoped и не получает скрытые
   restore-команды поверх legacy setters.

## RED→GREEN эталон будущей реализации

Повторный override сохраняет base только один раз; normal BYE и crash
возвращают owned policy; локальный другой/same-value/ABA setter сохраняется;
пересекающиеся аренды закрываются в обоих порядках без resurrection;
state/stack и pin/mute восстановлены точно; rejected unknown callsite не
создаёт lease; on-demand effective gate не подменяет requested state.
Проверяются также журнал controls, metadata snapshots и новые колсайты
под name rules. Только после этого можно обещать session rollback в UI.
