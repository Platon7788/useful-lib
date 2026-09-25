# Changelog

## Не выпущено

### Фаза 6 — учёт памяти (новый крейт)

- `ProfAlloc<A: GlobalAlloc>` — обёртка `#[global_allocator]` с
  `const fn new(inner, Config { callstack_depth, sample_bytes })`: пишет
  выделения, освобождения и перевыделения в поток установленного
  профайлера prof-core (`prof_core::mem`). Выключено — одна `Relaxed`-
  загрузка слова макросов (`ENABLED | MEMORY`); вход хука без рекурсии
  (поток «тихий», пока хук работает); тик освобождения — до возврата
  блока аллокатору, тик выделения — после (переиспользование адреса
  другим потоком упорядочено); перевыделение — освобождение старого до
  вызова аллокатора, выделение нового после. Рантайм:
  `set_enabled`, `set_callstack_depth`, `set_sample_bytes`.
- Стеки (Windows x86-64 / AArch64, прямая линковка с ntdll):
  `RtlCaptureStackBackTrace`, дедупликация в таблице без блокировок и без
  выделений на горячем пути (открытая адресация по 64-битному хешу,
  сверка адресов), калибровка пропуска кадров аллокатора по
  `RtlLookupFunctionEntry`, журнал `DefCallstack` / `DefModule` для
  коллектора (`prof_core::mem::DefSource`; модули —
  `RtlPcToFileHeader` / `RtlImageNtHeader` / `LdrGetDllFullName` под
  `LdrAddRefDll`). На прочих целях стеков нет (`callstacks_supported`).
- Пулы и ручной учёт — реэкспорт `prof_core::pool!`, `Pool` (`scope`,
  `record_alloc[_with]`, `record_free`, `record_realloc`);
  `callstack(depth)` — стек вызывающего для ручных записей;
  `function_start(addr)`; `stats()`.
- Пример `examples/leak_and_churn.rs`, интеграционные тесты (утечка со
  стеком в функцию утечки, выключенный учёт, событийность, потоки и
  деструкторы TLS, семплинг), loom-модель таблицы стеков, бенч
  `benches/alloc.rs`.
