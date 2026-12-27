//! Загрузка PDB с symbol server (фича `symbol-server`, только при явном
//! списке [`SymbolConfig::servers`] и заданном кэше): `GET
//! {url}/{name}/{GUIDAGE}/{name}` потоком во временный файл кэша, затем
//! переименование — прерванная загрузка не оставляет «целый» файл.
//! Сжатые `name.pd_` (CAB) не поддерживаются.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::LazyLock;

use crate::config::SymbolConfig;
use crate::locate::CodeView;

/// Предел размера загрузки: PDB крупнейших продуктов — единицы ГБ.
const MAX_BYTES: u64 = 8 << 30;

/// Общий агент: соединения переиспользуются, TLS и корневые сертификаты — системные.
static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .build()
        .new_agent()
});

/// Скачать PDB в кэш; путь готового файла (GUID/age сверит вызывающий).
pub(crate) fn fetch_pdb(cfg: &SymbolConfig, cv: &CodeView) -> Option<PathBuf> {
    let cache = cfg.cache_dir.as_ref()?;
    if cfg.servers.is_empty() {
        return None;
    }
    // Имя из данных модуля — в путь кэша и URL только простым именем.
    let name = crate::locate::plain_name(cv.pdb_name())?;
    let key = cv.symstore_key();
    let dir = cache.join(name).join(&key);
    let dest = dir.join(name);
    if dest.is_file() {
        return Some(dest);
    }
    for server in &cfg.servers {
        let url = format!("{}/{name}/{key}/{name}", server.trim_end_matches('/'));
        if download(&url, &dir, &dest).is_ok() {
            return Some(dest);
        }
    }
    None
}

fn download(url: &str, dir: &std::path::Path, dest: &std::path::Path) -> io::Result<()> {
    let resp = AGENT.get(url).call().map_err(io::Error::other)?;
    fs::create_dir_all(dir)?;
    let part = dest.with_extension(format!("part{}", std::process::id()));
    let result = (|| {
        let mut reader = resp
            .into_body()
            .into_with_config()
            .limit(MAX_BYTES)
            .reader();
        let mut out = fs::File::create(&part)?;
        io::copy(&mut reader, &mut out)?;
        out.sync_all()?;
        drop(out);
        fs::rename(&part, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}
