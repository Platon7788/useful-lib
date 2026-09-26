# Changelog

## Не выпущено

- Ключ `callstack` (фаза 5b): `#[profile(callstack)]` — зоны колсайта со
  стеком вызовов глубины профайлера, `#[profile(callstack = N)]` — своей
  глубины (фича `callstack` prof-core; первый кадр — сама функция). На
  `async fn` — стек у зоны каждого `poll`. Аргументы разбираются как
  `syn::Meta` (голый путь `callstack` или `ключ = значение`).

- `#[profile]` для обычных и `async fn` (реэкспортируется `prof-core`,
  фича `macros`). Изменений в фазах 3–5a нет.
