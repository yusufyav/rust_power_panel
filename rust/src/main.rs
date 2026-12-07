mod diagnostics;
mod gpu;
mod sampler;
mod sensors;
mod types;
mod ui;

use std::process::ExitCode;
use std::time::Duration;

#[cfg(feature = "gui")]
pub(crate) const APP_ID: &str = "com.github.yusufyav.power_panel";

const DEFAULT_INTERVAL_SECS: f64 = 2.0;
const MIN_INTERVAL_SECS: f64 = 0.1;
const MAX_INTERVAL_SECS: f64 = 3600.0;

fn main() -> ExitCode {
    let mut args: Vec<String> = Vec::new();
    for arg in std::env::args_os() {
        match arg.into_string() {
            Ok(a) => args.push(a),
            Err(raw) => {
                eprintln!(
                    "❌ Geçersiz (UTF-8 olmayan) parametre: {}",
                    raw.to_string_lossy()
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let (args, interval) = strip_interval_args(&args);

    if args.len() > 2 {
        eprintln!("❌ Fazladan parametre: {}", args[2..].join(" "));
        eprintln!("Yardım için: {} --help", args[0]);
        return ExitCode::FAILURE;
    }

    if args.len() > 1 {
        match args[1].as_str() {
            "--help" | "-h" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "--cli" => {
                return ui::run_cli_mode(interval);
            }
            "--tui" => {
                return ui::run_tui_mode(interval);
            }
            "--gui2" => {
                return run_gui_mode(true, interval, &args);
            }
            "--debug" => {
                let rapl_path = sensors::find_rapl_path();
                let gpu = gpu::detect_gpu();
                diagnostics::run_diagnostics(rapl_path, &gpu);
                return ExitCode::SUCCESS;
            }
            "--version" | "-v" => {
                println!("PowerPanel v0.1.0");
                println!("Minimal power monitoring tool for Linux");
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!("❌ Bilinmeyen parametre: {}", args[1]);
                eprintln!("Yardım için: {} --help", args[0]);
                return ExitCode::FAILURE;
            }
        }
    }

    run_gui_mode(false, interval, &args)
}

#[cfg(feature = "gui")]
fn run_gui_mode(gui2: bool, interval: Duration, args: &[String]) -> ExitCode {
    if gui2 {
        ui::run_gui2(interval, args).into()
    } else {
        ui::run_gui(interval, args).into()
    }
}

#[cfg(not(feature = "gui"))]
fn run_gui_mode(_gui2: bool, _interval: Duration, _args: &[String]) -> ExitCode {
    eprintln!("❌ Bu binary GUI desteği olmadan derlendi. --cli veya --tui kullanın.");
    ExitCode::FAILURE
}

fn strip_interval_args(args: &[String]) -> (Vec<String>, Duration) {
    let mut filtered = Vec::with_capacity(args.len());
    if let Some(argv0) = args.first() {
        filtered.push(argv0.clone());
    }

    let mut interval_secs = DEFAULT_INTERVAL_SECS;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--interval" {
            match args.get(i + 1) {
                // Değer yerine başka bir seçenek geldiyse onu tüketme; ayrıca doğrulanır.
                Some(value) if is_option_like(value) || is_control_arg(value) => {
                    eprintln!(
                        "Geçersiz --interval değeri; varsayılan {DEFAULT_INTERVAL_SECS:.1} sn kullanılacak"
                    );
                    interval_secs = DEFAULT_INTERVAL_SECS;
                    i += 1;
                }
                Some(value) => {
                    interval_secs = parse_interval_secs(value);
                    i += 2;
                }
                None => {
                    eprintln!(
                        "Geçersiz --interval değeri; varsayılan {DEFAULT_INTERVAL_SECS:.1} sn kullanılacak"
                    );
                    interval_secs = DEFAULT_INTERVAL_SECS;
                    i += 1;
                }
            }
        } else {
            filtered.push(args[i].clone());
            i += 1;
        }
    }

    (filtered, Duration::from_secs_f64(interval_secs))
}

// `-x`, `--typo` gibi seçenekler aralık değeri olarak tüketilmez; `-1` gibi sayılar
// tüketilir ve ≤0 olduğu için varsayılana düşer.
fn is_option_like(value: &str) -> bool {
    value.starts_with('-') && value.parse::<f64>().is_err()
}

fn is_control_arg(value: &str) -> bool {
    matches!(
        value,
        "--help"
            | "-h"
            | "--version"
            | "-v"
            | "--cli"
            | "--tui"
            | "--gui2"
            | "--debug"
            | "--interval"
    )
}

fn parse_interval_secs(value: &str) -> f64 {
    match value.parse::<f64>() {
        Ok(parsed) if parsed.is_finite() && parsed > 0.0 => {
            parsed.clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS)
        }
        _ => {
            eprintln!(
                "Geçersiz --interval değeri; varsayılan {DEFAULT_INTERVAL_SECS:.1} sn kullanılacak"
            );
            DEFAULT_INTERVAL_SECS
        }
    }
}

fn print_help() {
    println!("PowerPanel - Minimal Linux Güç İzleme Aracı");
    println!();
    println!("KULLANIM:");
    println!("  power_panel [SEÇENEKLER]");
    println!();
    println!("SEÇENEKLER:");
    println!("  --help, -h       Bu yardım mesajını gösterir");
    println!("  --version, -v    Versiyon bilgisini gösterir");
    println!("  --cli            CLI (Terminal) modunda çalıştır");
    println!("  --tui            TUI (Bar görünümlü) modunda çalıştır");
    println!("  --gui2           Alternatif bar-görünümlü GUI modunda çalıştır");
    println!("  --interval <saniye>  Güncelleme aralığı (varsayılan: 2.0)");
    println!("  --debug          Sensör teşhisini çalıştır ve çık");
    println!();
    println!("ÖRNEKLER:");
    println!("  power_panel              # GUI modunda çalıştır (varsayılan)");
    println!("  power_panel --cli        # Terminal modunda sürekli güncelleme");
    println!("  power_panel --debug      # Sensör erişimini ve GPU durumunu kontrol et");
    println!();
    println!("ÖZELLİKLER:");
    println!("  • CPU/GPU güç tüketimi ve sıcaklık");
    println!("  • GPU decode/encode kullanımı");
    println!("  • AMD, Intel, Nvidia desteği");
    println!("  • Düşük kaynak kullanımı (<10 MB RAM)");
}
