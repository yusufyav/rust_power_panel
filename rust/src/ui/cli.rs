use crate::sampler::{sleep_polling, Sampler};
use crate::sensors::{detect_cpu_temp_path, read_u64};
use crate::types::{total_watt, usage_percent, CombinedProc, GpuData, GpuKind};
use std::process::ExitCode;
use std::time::Duration;

/// Kareyi String'e yazar (String'e yazım başarısız olamaz).
macro_rules! outln {
    ($out:expr, $($arg:tt)*) => {{
        use std::fmt::Write as _;
        let _ = writeln!($out, $($arg)*);
    }};
}
pub(super) use outln;

pub(super) fn cli_row(plain: &str, colored: &str, w: usize) -> String {
    let pad = w.saturating_sub(plain.chars().count());
    format!(
        "\x1B[2m│\x1B[0m {}{} \x1B[2m│\x1B[0m",
        colored,
        " ".repeat(pad)
    )
}

pub(super) fn cli_temp_color(t: f32) -> &'static str {
    if t >= 80.0 {
        "\x1B[91m"
    } else if t >= 60.0 {
        "\x1B[93m"
    } else {
        "\x1B[92m"
    }
}

pub(super) fn cli_titled_sep(title: &str, w: usize) -> String {
    let inner = w + 2;
    let prefix = format!("─── {} ", title);
    let plen = prefix.chars().count();
    let remaining = inner.saturating_sub(plen);
    format!("\x1B[2m├{}{}┤\x1B[0m", prefix, "─".repeat(remaining))
}

fn render_cli_frame(
    cpu_watt: Option<f32>,
    cpu_temp: f32,
    cpu_percent: u32,
    gpu: &GpuData,
    ram_used_mb: u32,
    ram_total_mb: u32,
) -> String {
    let mut out = String::new();

    const W: usize = 38; // inner content width (between flanking spaces inside │)

    // ANSI
    const R: &str = "\x1B[0m";
    const BD: &str = "\x1B[1m";
    const DM: &str = "\x1B[2m";
    const CY: &str = "\x1B[96m";
    const YL: &str = "\x1B[93m";
    const GN: &str = "\x1B[92m";
    const WH: &str = "\x1B[97m";
    const BL: &str = "\x1B[94m";
    const PR: &str = "\x1B[95m";

    let top = format!("{DM}┌{}┐{R}", "─".repeat(W + 2));
    let mid = format!("{DM}├{}┤{R}", "─".repeat(W + 2));
    let bot = format!("{DM}└{}┘{R}", "─".repeat(W + 2));

    let total = total_watt(cpu_watt, gpu.watt, gpu.watt_in_cpu_package);
    let cpu_watt = cpu_watt.unwrap_or(0.0);

    out.push_str("\x1B[2J\x1B[H");

    // ── Title ─────────────────────────────────────────────────────────────────
    // "PowerPanel" 10 + 21 spaces + "{:6.1}W" 7 = 38
    let title_p = format!("PowerPanel{:<21}{:6.1}W", "", total);
    let title_r = format!("{BD}{CY}PowerPanel{R}{:<21}{BD}{WH}{:6.1}W{R}", "", total);
    outln!(out, "{top}");
    outln!(out, "{}", cli_row(&title_p, &title_r, W));
    outln!(out, "{mid}");

    // ── CPU ───────────────────────────────────────────────────────────────────
    let cpu_tc = cli_temp_color(cpu_temp);
    let cpu_uc = if cpu_percent >= 90 {
        "\x1B[91m"
    } else if cpu_percent >= 75 {
        "\x1B[93m"
    } else {
        "\x1B[92m"
    };
    let cpu_p = format!(
        "CPU  {:6.1}W   {:3.0}°C   ●{:>3}%",
        cpu_watt,
        cpu_temp.floor(),
        cpu_percent
    );
    let cpu_r = format!(
        "{YL}CPU{R}  {WH}{:6.1}W{R}   {cpu_tc}{:3.0}°C{R}   {cpu_uc}●{:>3}%{R}",
        cpu_watt,
        cpu_temp.floor(),
        cpu_percent
    );
    outln!(out, "{}", cli_row(&cpu_p, &cpu_r, W));

    // ── GPU ───────────────────────────────────────────────────────────────────
    let gpu_tc = cli_temp_color(gpu.temp);
    let gpu_has_pct = !matches!(gpu.kind, GpuKind::Unknown | GpuKind::Intel);
    let gpu_uc = if gpu.gfx_percent >= 90 {
        "\x1B[91m"
    } else if gpu.gfx_percent >= 75 {
        "\x1B[93m"
    } else {
        "\x1B[92m"
    };
    let gpu_p = if gpu_has_pct {
        format!(
            "GPU  {:6.1}W   {:3.0}°C   ●{:>3}%",
            gpu.watt,
            gpu.temp.floor(),
            gpu.gfx_percent
        )
    } else {
        format!("GPU  {:6.1}W   {:3.0}°C   ●  —", gpu.watt, gpu.temp.floor())
    };
    let gpu_r = if gpu_has_pct {
        format!(
            "{GN}GPU{R}  {WH}{:6.1}W{R}   {gpu_tc}{:3.0}°C{R}   {gpu_uc}●{:>3}%{R}",
            gpu.watt,
            gpu.temp.floor(),
            gpu.gfx_percent
        )
    } else {
        format!(
            "{GN}GPU{R}  {WH}{:6.1}W{R}   {gpu_tc}{:3.0}°C{R}   ●  —",
            gpu.watt,
            gpu.temp.floor()
        )
    };
    outln!(out, "{}", cli_row(&gpu_p, &gpu_r, W));

    // ── RAM ───────────────────────────────────────────────────────────────────
    if ram_total_mb > 0 {
        let ram_pct = usage_percent(ram_used_mb, ram_total_mb);
        let ram_uc = if ram_pct >= 90 {
            "\x1B[91m"
        } else if ram_pct >= 75 {
            "\x1B[93m"
        } else {
            "\x1B[92m"
        };
        let ram_p = format!(
            "RAM   {:>5}/{:>5} MB   ●{:>3}%",
            ram_used_mb, ram_total_mb, ram_pct
        );
        let ram_r = format!(
            "{YL}RAM{R}   {BL}{:>5}/{:>5} MB{R}   {ram_uc}●{:>3}%{R}",
            ram_used_mb, ram_total_mb, ram_pct
        );
        outln!(out, "{}", cli_row(&ram_p, &ram_r, W));
    }

    // ── VRAM ──────────────────────────────────────────────────────────────────
    if gpu.vram_total_mb > 0 {
        let vram_pct = usage_percent(gpu.vram_used_mb, gpu.vram_total_mb);
        let vram_uc = if vram_pct >= 90 {
            "\x1B[91m"
        } else if vram_pct >= 75 {
            "\x1B[93m"
        } else {
            "\x1B[92m"
        };
        let vram_p = format!(
            "VRAM  {:>5}/{:>5} MB   ●{:>3}%",
            gpu.vram_used_mb, gpu.vram_total_mb, vram_pct
        );
        let vram_r = format!(
            "{GN}VRAM{R}  {BL}{:>5}/{:>5} MB{R}   {vram_uc}●{:>3}%{R}",
            gpu.vram_used_mb, gpu.vram_total_mb, vram_pct
        );
        outln!(out, "{}", cli_row(&vram_p, &vram_r, W));
    }

    // ── Process section (GFX / DEC / ENC / SM% combined) ─────────────────────
    let has_compute = !gpu.compute_procs.is_empty();
    if !gpu.media_procs.is_empty() || has_compute {
        outln!(out, "{}", cli_titled_sep("Procs", W));

        let combined = CombinedProc::from_gpu(gpu);

        let fmt_v = |v: Option<u32>| -> String {
            match v {
                Some(x) if x > 0 => format!("{:>4}%", x),
                _ => "   —".to_string(),
            }
        };

        if has_compute {
            let hdr_p = format!(
                "{:<12} {:>5} {:>5} {:>5} {:>5}",
                "Process", "GFX", "DEC", "ENC", "SM%"
            );
            let hdr_r = format!(
                "{DM}{:<12} {:>5} {:>5} {:>5} {:>5}{R}",
                "Process", "GFX", "DEC", "ENC", "SM%"
            );
            outln!(out, "{}", cli_row(&hdr_p, &hdr_r, W));
        } else {
            let hdr_p = format!("{:<12} {:>5} {:>5} {:>5}", "Process", "GFX", "DEC", "ENC");
            let hdr_r = format!(
                "{DM}{:<12} {:>5} {:>5} {:>5}{R}",
                "Process", "GFX", "DEC", "ENC"
            );
            outln!(out, "{}", cli_row(&hdr_p, &hdr_r, W));
        }

        for proc in combined.iter().take(4) {
            let name_t: String = if proc.name.chars().count() > 11 {
                format!("{}…", proc.name.chars().take(10).collect::<String>())
            } else {
                proc.name.clone()
            };
            if has_compute {
                let row_p = format!(
                    "  {:<10} {:>5} {:>5} {:>5} {:>5}",
                    name_t,
                    fmt_v(proc.gfx),
                    fmt_v(proc.dec),
                    fmt_v(proc.enc),
                    fmt_v(proc.sm)
                );
                let row_r = format!(
                    "  {PR}{:<10}{R} {WH}{:>5} {:>5} {:>5} {:>5}{R}",
                    name_t,
                    fmt_v(proc.gfx),
                    fmt_v(proc.dec),
                    fmt_v(proc.enc),
                    fmt_v(proc.sm)
                );
                // Bayat ölçüm: satır soluk (ANSI dim) gösterilir.
                let row_r = if proc.stale {
                    format!("{DM}{row_p}{R}")
                } else {
                    row_r
                };
                outln!(out, "{}", cli_row(&row_p, &row_r, W));
            } else {
                let row_p = format!(
                    "  {:<10} {:>5} {:>5} {:>5}",
                    name_t,
                    fmt_v(proc.gfx),
                    fmt_v(proc.dec),
                    fmt_v(proc.enc)
                );
                let row_r = format!(
                    "  {PR}{:<10}{R} {WH}{:>5} {:>5} {:>5}{R}",
                    name_t,
                    fmt_v(proc.gfx),
                    fmt_v(proc.dec),
                    fmt_v(proc.enc)
                );
                // Bayat ölçüm: satır soluk (ANSI dim) gösterilir.
                let row_r = if proc.stale {
                    format!("{DM}{row_p}{R}")
                } else {
                    row_r
                };
                outln!(out, "{}", cli_row(&row_p, &row_r, W));
            }
        }
    }

    outln!(out, "{bot}");
    out
}

/// Kareyi stdout'a yazar. `None`: devam et. `Some(kod)`: döngüyü bu çıkış koduyla bitir
/// (okuyucu pipe'ı kapattıysa — `| head` — başarı, diğer yazma hatalarında hata).
pub(super) fn write_frame(frame: &str) -> Option<ExitCode> {
    use std::io::{ErrorKind, Write};
    let mut stdout = std::io::stdout().lock();
    match stdout
        .write_all(frame.as_bytes())
        .and_then(|_| stdout.flush())
    {
        Ok(()) => None,
        Err(e) if e.kind() == ErrorKind::BrokenPipe => Some(ExitCode::SUCCESS),
        Err(e) => {
            eprintln!("stdout yazılamadı: {e}");
            Some(ExitCode::FAILURE)
        }
    }
}

pub(crate) fn run_cli_mode(interval: Duration) -> ExitCode {
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Tokio runtime başlatılamadı: {e}");
            return ExitCode::FAILURE;
        }
    };
    rt.block_on(async {
        let mut sampler = Sampler::new();
        tokio::time::sleep(sampler.prime_remaining()).await;

        let cpu_temp_path = detect_cpu_temp_path();

        loop {
            let cpu_temp = if let Some(ref path) = cpu_temp_path {
                read_u64(path).map(|v| v as f32 / 1000.0).unwrap_or(0.0)
            } else {
                0.0
            };

            let sample = sampler.read();

            let frame = render_cli_frame(
                sample.cpu_watt,
                cpu_temp,
                sample.cpu_percent,
                &sample.gpu,
                sample.ram_used_mb,
                sample.ram_total_mb,
            );
            if let Some(code) = write_frame(&frame) {
                return code;
            }

            sleep_polling(&mut sampler, interval).await;
        }
    })
}
