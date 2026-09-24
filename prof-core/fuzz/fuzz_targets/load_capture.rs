//! Загрузчик файла `.prof`: с футером, без футера, с битым индексом.
//! Вход — валидный заголовок + произвольный хвост, чтобы фаззер сразу
//! доходил до кадров, индекса и футера.
#![no_main]

use libfuzzer_sys::fuzz_target;
use prof_core::StreamInfo;
use prof_core::export::{file_index, load_capture, save_capture};

fuzz_target!(|data: &[u8]| {
    let mut file = Vec::with_capacity(data.len() + 128);
    StreamInfo::default().encode(&mut file);
    file.extend_from_slice(data);
    let _ = file_index(&file);
    if let Ok(capture) = load_capture(&file) {
        // Что загрузилось, то сохраняется и снова читается.
        let mut again = Vec::new();
        if save_capture(&capture, &mut again).is_ok() {
            let _ = load_capture(&again);
        }
    }
    let _ = load_capture(data);
});
