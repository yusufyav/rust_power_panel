#[cfg(debug_assertions)]
use crate::diagnostics::run_diagnostics;
use crate::gpu::GpuBackend;
use crate::sampler::Sampler;
use crate::sensors::{detect_cpu_temp_path, read_u64};
use crate::types::SensorData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sysinfo::Components;
use tokio::sync::watch;

// ── Sensör thread (her iki stil için ortak) ──────────────────────────────────

/// `stop` true olunca (pencere kapanınca) thread en geç bir GFX örnek aralığında çıkar.
pub(super) fn spawn_sensor_thread(
    data_tx: watch::Sender<SensorData>,
    interval: Duration,
    stop: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        // İkinci instance: D-Bus kaydı panelin zaten açık olduğunu gösterdiyse sensörlere hiç girme.
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("Tokio runtime başlatılamadı: {e}");
                return;
            }
        };
        rt.block_on(async move {
            // CPU sıcaklık sensörünü kernel'den direkt okumak için
            let cpu_temp_path = detect_cpu_temp_path();
            // sysinfo bileşen taraması yavaştır (~20–150 ms) ve yalnız hwmon sıcaklık yolu
            // bulunamazsa gerekir. Gerekirse priming ile paralel ayrı thread'de başlatılır.
            let mut comps_scan = cpu_temp_path
                .is_none()
                .then(|| std::thread::spawn(Components::new_with_refreshed_list));
            let mut comps: Option<Components> = None;
            let mut sampler = Sampler::new();

            // TEŞHİS MOTORUNU ÇALIŞTIRIYORUZ
            #[cfg(debug_assertions)]
            run_diagnostics(sampler.cpu_energy_path(), sampler.gpu_backend());

            tokio::time::sleep(sampler.prime_remaining()).await;

            let gfx_sample_interval = Duration::from_millis(200);
            let mut last_gfx_sample: Option<Instant> = None;
            let mut last_full_read: Option<Instant> = None;
            let mut gfx_max: u32 = 0;
            let mut seq: u64 = 0;

            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();

                // Quick GFX sample every 200ms — catches bursts that slower polling misses.
                if last_gfx_sample
                    .is_none_or(|last| now.saturating_duration_since(last) >= gfx_sample_interval)
                {
                    match sampler.gpu_backend() {
                        GpuBackend::Nvidia(nvml) => {
                            if let Ok(dev) = nvml.device_by_index(0) {
                                if let Ok(util) = dev.utilization_rates() {
                                    gfx_max = gfx_max.max(util.gpu);
                                }
                            }
                        }
                        GpuBackend::Amd { device_path, .. } => {
                            if let Ok(v) = read_u64(&format!("{}/gpu_busy_percent", device_path)) {
                                gfx_max = gfx_max.max(v as u32);
                            }
                        }
                        _ => {}
                    }
                    // Enerji sayaçlarını sık oku: uzun aralıklarda taşma kaybı olmasın.
                    sampler.poll_counters();
                    last_gfx_sample = Some(now);
                }

                // Full sensor read: immediately on first tick, then at the configured interval.
                if last_full_read.is_none_or(|last| now.saturating_duration_since(last) >= interval)
                {
                    let cpu_temp = if let Some(ref path) = cpu_temp_path {
                        read_u64(path).map(|v| v as f32 / 1000.0).unwrap_or(0.0)
                    } else {
                        let comps = comps.get_or_insert_with(|| {
                            comps_scan
                                .take()
                                .and_then(|h| h.join().ok())
                                .unwrap_or_else(Components::new_with_refreshed_list)
                        });
                        comps.refresh(false);
                        let mut temp = 0.0f32;
                        let mut found_die = false;
                        for c in comps.iter() {
                            let lbl = c.label().to_lowercase();
                            if lbl == "tdie" {
                                if let Some(t) = c.temperature() {
                                    temp = t;
                                    found_die = true;
                                    break;
                                }
                            }
                        }
                        if !found_die {
                            for c in comps.iter() {
                                let lbl = c.label().to_lowercase();
                                if lbl == "tctl"
                                    || lbl.contains("k10")
                                    || lbl.contains("composite")
                                    || lbl.contains("package")
                                {
                                    if let Some(t) = c.temperature() {
                                        if t > temp {
                                            temp = t;
                                        }
                                    }
                                }
                            }
                        }
                        temp
                    };

                    let mut sample = sampler.read();
                    let gpu = &mut sample.gpu;

                    // Use max GFX seen over the current full-read interval.
                    gpu.gfx_percent = gpu.gfx_percent.max(gfx_max);
                    gfx_max = 0;

                    seq += 1;
                    let gpu = sample.gpu;
                    // GUI bekleyen alıcıyla anında uyanır (polling yok).
                    data_tx.send_replace(SensorData {
                        seq,
                        cpu_temp,
                        cpu_watt: sample.cpu_watt.unwrap_or(0.0),
                        cpu_watt_valid: sample.cpu_watt.is_some(),
                        gpu_temp: gpu.temp,
                        gpu_watt: gpu.watt,
                        gpu_watt_in_cpu_package: gpu.watt_in_cpu_package,
                        media_procs: gpu.media_procs,
                        compute_procs: gpu.compute_procs,
                        gpu_kind: gpu.kind,
                        vram_used_mb: gpu.vram_used_mb,
                        vram_total_mb: gpu.vram_total_mb,
                        gpu_gfx_percent: gpu.gfx_percent,
                        cpu_percent: sample.cpu_percent,
                        ram_used_mb: sample.ram_used_mb,
                        ram_total_mb: sample.ram_total_mb,
                    });
                    last_full_read = Some(now);
                }

                let now = Instant::now();
                let next_gfx_sample = last_gfx_sample
                    .map(|last| {
                        gfx_sample_interval.saturating_sub(now.saturating_duration_since(last))
                    })
                    .unwrap_or(Duration::ZERO);
                let next_full_read = last_full_read
                    .map(|last| interval.saturating_sub(now.saturating_duration_since(last)))
                    .unwrap_or(Duration::ZERO);
                let sleep_duration = next_gfx_sample.min(next_full_read);
                if !sleep_duration.is_zero() {
                    tokio::time::sleep(sleep_duration).await;
                }
            }
        });
    });
}
