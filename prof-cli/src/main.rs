//! `prof` — анализ захватов prof-core из командной строки (SPEC §6).
//!
//! Команды: `info`, `stats`, `hitches`, `find`, `diff`, `check`,
//! `export-chrome` (и `export --chrome`). Везде — таблицы для людей и
//! `--json` для машин. Коды выхода: 0 — успех, 1 — `check` нашёл `Error`
//! (или `diff --fail-on-regression` — регрессию), 2 — ошибка чтения,
//! разбора бюджетов или аргументов.

// Испорченный PDB не должен ронять CLI: паники разборщиков символов
// (`pdb2` режет срезы по полям чужого файла) ловит `prof-symbols`
// (`catch_unwind`), а при `panic = "abort"` ловить нечего — процесс
// умер бы на первом битом PDB. Поэтому сборка с abort запрещена.
#[cfg(panic = "abort")]
compile_error!(
    "prof-cli must be built with panic = \"unwind\": a corrupt PDB would abort the process \
     (prof-symbols catches parser panics with catch_unwind)"
);

mod check;
mod commands;
mod load;
mod symbols;
mod table;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

use crate::symbols::SymbolArgs;

/// Анализ захватов prof-core (`.prof`): сводка, статистика, фризы, поиск
/// зон, сравнение, проверка бюджетов для CI, экспорт в Chrome Trace.
#[derive(Debug, Parser)]
#[command(name = "prof", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Порядок строк `stats`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum SortBy {
    /// Собственное время.
    #[value(name = "self")]
    SelfTime,
    /// Инклюзивное время.
    Total,
    /// Число вызовов.
    Count,
    /// Средний вызов.
    Mean,
    /// 95-й перцентиль.
    P95,
    /// Самый долгий вызов.
    Max,
}

/// Группировка экземпляров `find`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Group {
    /// По потоку.
    Thread,
    /// По колсайту родителя.
    Parent,
    /// По тексту зоны.
    Text,
    /// По колсайту.
    Callsite,
}

/// Метрика `diff`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Metric {
    /// «На кадр», если кадры есть в обоих захватах, иначе «на вызов».
    Auto,
    /// Инклюзивное время на кадр.
    Frame,
    /// Среднее время вызова.
    Call,
}

/// Формат отчёта `check`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Format {
    /// Текст для терминала.
    Text,
    /// Markdown (комментарий к PR).
    Md,
    /// JSON.
    Json,
    /// JUnit XML (CI-системы).
    Junit,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Заголовок, потоки, наборы кадров, потери, накладные расходы.
    Info {
        /// Файл захвата.
        file: PathBuf,
        /// JSON вместо таблиц.
        #[arg(long)]
        json: bool,
        /// Символизировать стеки памяти: PDB по пути из модуля и рядом с
        /// ним, каталоги `--symbol-path`, локальные каталоги
        /// `_NT_SYMBOL_PATH` (сеть не используется).
        #[arg(long)]
        symbols: bool,
        /// Каталог символов или `;`-список в формате `_NT_SYMBOL_PATH`
        /// (раскладка symbol store поддерживается); можно несколько раз.
        /// Включает `--symbols`.
        #[arg(long, value_name = "PATHS")]
        symbol_path: Vec<String>,
        /// Показывать служебные кадры профайлера в стеках (глобальный
        /// аллокатор, захват стека, `prof_core::…`); по умолчанию скрыты.
        #[arg(long)]
        all_frames: bool,
    },
    /// Статистика колсайтов (всё время или окно).
    Stats {
        /// Файл захвата.
        file: PathBuf,
        /// Сколько строк показать.
        #[arg(long, default_value_t = 30)]
        top: usize,
        /// Отдельная таблица на каждый поток.
        #[arg(long)]
        thread: bool,
        /// Порядок строк.
        #[arg(long, value_enum, default_value_t = SortBy::SelfTime)]
        sort: SortBy,
        /// Набор кадров для колонки «вызовов на кадр» (`main` — главный).
        #[arg(long, default_value = "main")]
        frame: String,
        /// Окно `START..END` в мс от начала захвата (любой край можно
        /// опустить: `..500`, `100..`).
        #[arg(long)]
        range: Option<String>,
        /// JSON вместо таблиц.
        #[arg(long)]
        json: bool,
        /// Символизировать стеки памяти: PDB по пути из модуля и рядом с
        /// ним, каталоги `--symbol-path`, локальные каталоги
        /// `_NT_SYMBOL_PATH` (сеть не используется).
        #[arg(long)]
        symbols: bool,
        /// Каталог символов или `;`-список в формате `_NT_SYMBOL_PATH`
        /// (раскладка symbol store поддерживается); можно несколько раз.
        /// Включает `--symbols`.
        #[arg(long, value_name = "PATHS")]
        symbol_path: Vec<String>,
        /// Показывать служебные кадры профайлера в стеках (глобальный
        /// аллокатор, захват стека, `prof_core::…`); по умолчанию скрыты.
        #[arg(long)]
        all_frames: bool,
    },
    /// Фризы набора кадров и их виновники.
    Hitches {
        /// Файл захвата.
        file: PathBuf,
        /// Набор кадров (`main` — главный).
        #[arg(long, default_value = "main")]
        frame: String,
        /// Бюджет кадра, мс (кадр длиннее — фриз).
        #[arg(long)]
        budget_ms: Option<f64>,
        /// Фриз: кадр длиннее `k × скользящая медиана`.
        #[arg(long, default_value_t = 2.0)]
        k: f64,
        /// Окно скользящей медианы, кадров.
        #[arg(long, default_value_t = 120)]
        window: usize,
        /// Сколько фризов показать (самые длинные).
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// Виновников на фриз.
        #[arg(long, default_value_t = 3)]
        culprits: usize,
        /// JSON вместо таблиц.
        #[arg(long)]
        json: bool,
    },
    /// Найти все экземпляры зоны: распределение, группы, самые долгие.
    Find {
        /// Файл захвата.
        file: PathBuf,
        /// Имя колсайта (точно) или подстрока с `--contains`.
        name: String,
        /// Искать подстроку в имени или пути функции.
        #[arg(long)]
        contains: bool,
        /// Только поток с этим id.
        #[arg(long)]
        thread: Option<u32>,
        /// Группировать экземпляры.
        #[arg(long, value_enum)]
        group: Option<Group>,
        /// Сколько самых долгих экземпляров показать.
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// JSON вместо таблиц.
        #[arg(long)]
        json: bool,
    },
    /// Сравнить два захвата: регрессии и улучшения по колсайтам.
    Diff {
        /// Базовый захват.
        base: PathBuf,
        /// Новый захват.
        new: PathBuf,
        /// Строк в каждом списке.
        #[arg(long, default_value_t = 20)]
        top: usize,
        /// Показать все строки, а не только значимые.
        #[arg(long)]
        all: bool,
        /// Относительный порог значимости (0.10 = 10 %).
        #[arg(long, default_value_t = 0.10)]
        rel: f64,
        /// Абсолютный порог значимости, мкс.
        #[arg(long, default_value_t = 1.0)]
        min_abs_us: f64,
        /// Сколько σ шума должно быть в изменении.
        #[arg(long, default_value_t = 3.0)]
        sigma: f64,
        /// Метрика.
        #[arg(long, value_enum, default_value_t = Metric::Auto)]
        metric: Metric,
        /// Набор кадров (`main` — главный).
        #[arg(long, default_value = "main")]
        frame: String,
        /// Код выхода 1, если есть значимые регрессии.
        #[arg(long)]
        fail_on_regression: bool,
        /// JSON вместо таблиц.
        #[arg(long)]
        json: bool,
    },
    /// Проверить бюджеты и правила гигиены (CI): код выхода 1 при `Error`.
    Check {
        /// Файл захвата.
        file: PathBuf,
        /// Бюджеты (TOML, схема — `prof_core::insights::Budgets`).
        #[arg(long)]
        budgets: Option<PathBuf>,
        /// Базовый захват для правила регрессий.
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Формат отчёта.
        #[arg(long, value_enum, default_value_t = Format::Text)]
        format: Format,
        /// То же, что `--format json`.
        #[arg(long)]
        json: bool,
    },
    /// Экспорт в Chrome Trace Event JSON (Perfetto, chrome://tracing).
    ExportChrome {
        /// Файл захвата.
        file: PathBuf,
        /// Куда писать JSON.
        out: PathBuf,
    },
    /// Экспорт (форма SPEC: `prof export run.prof --chrome out.json`).
    Export {
        /// Файл захвата.
        file: PathBuf,
        /// Chrome Trace Event JSON.
        #[arg(long)]
        chrome: PathBuf,
    },
}

/// Ошибка команды: сообщение и код выхода.
#[derive(Debug)]
pub(crate) struct Fail {
    pub code: u8,
    pub message: String,
}

impl Fail {
    /// Ошибка чтения/разбора (код 2).
    pub(crate) fn input(message: impl Into<String>) -> Self {
        Self {
            code: 2,
            message: message.into(),
        }
    }
}

/// Результат команды: текст для stdout и код выхода.
pub(crate) struct Output {
    pub text: String,
    pub code: u8,
}

impl Output {
    pub(crate) fn ok(text: String) -> Self {
        Self { text, code: 0 }
    }
}

fn run(cli: Cli) -> Result<Output, Fail> {
    match cli.command {
        Command::Info {
            file,
            json,
            symbols,
            symbol_path,
            all_frames,
        } => commands::info(
            &file,
            json,
            &SymbolArgs::new(symbols, symbol_path, all_frames),
        ),
        Command::Stats {
            file,
            top,
            thread,
            sort,
            frame,
            range,
            json,
            symbols,
            symbol_path,
            all_frames,
        } => commands::stats(&commands::StatsArgs {
            file,
            top,
            thread,
            sort,
            frame,
            range,
            json,
            symbols: SymbolArgs::new(symbols, symbol_path, all_frames),
        }),
        Command::Hitches {
            file,
            frame,
            budget_ms,
            k,
            window,
            top,
            culprits,
            json,
        } => commands::hitches(&commands::HitchArgs {
            file,
            frame,
            budget_ms,
            k,
            window,
            top,
            culprits,
            json,
        }),
        Command::Find {
            file,
            name,
            contains,
            thread,
            group,
            top,
            json,
        } => commands::find(&commands::FindArgs {
            file,
            name,
            contains,
            thread,
            group,
            top,
            json,
        }),
        Command::Diff {
            base,
            new,
            top,
            all,
            rel,
            min_abs_us,
            sigma,
            metric,
            frame,
            fail_on_regression,
            json,
        } => commands::diff(&commands::DiffArgs {
            base,
            new,
            top,
            all,
            rel,
            min_abs_us,
            sigma,
            metric,
            frame,
            fail_on_regression,
            json,
        }),
        Command::Check {
            file,
            budgets,
            baseline,
            format,
            json,
        } => check::check(
            &file,
            budgets.as_deref(),
            baseline.as_deref(),
            if json { Format::Json } else { format },
        ),
        Command::ExportChrome { file, out } | Command::Export { file, chrome: out } => {
            commands::export_chrome(&file, &out)
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(out) => {
            let mut stdout = io::stdout().lock();
            // Закрытый конвейер (`prof stats … | head`) — не ошибка.
            match stdout
                .write_all(out.text.as_bytes())
                .and_then(|()| stdout.flush())
            {
                Ok(()) => ExitCode::from(out.code),
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::from(out.code),
                Err(e) => {
                    eprintln!("prof: {e}");
                    ExitCode::from(2)
                }
            }
        }
        Err(fail) => {
            eprintln!("prof: {}", fail.message);
            ExitCode::from(fail.code)
        }
    }
}
