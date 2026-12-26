//! Transcribes a raw 16 kHz mono f32 file: `transcribe_raw <model> <samples.f32>`.
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&args[2]).unwrap();
    let samples: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    let options = fig_captions::TranscribeOptions { language: "en".into(), translate_to_english: false };
    let words = fig_captions::transcribe(&samples, std::path::Path::new(&args[1]), &options, 0.0, |_| {}, Arc::new(AtomicBool::new(false)));
    match words {
        Ok(w) => println!("{}", w.iter().map(|w| format!("{:.2}\t{}", w.start_sec, w.text)).collect::<Vec<_>>().join("\n")),
        Err(e) => println!("ERR {e}"),
    }
}
