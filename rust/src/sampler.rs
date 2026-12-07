//! cli / tui / gui-worker için ortak sensör örnekleyici: CPU gücü, CPU%, RAM ve GPU.
//! CPU sıcaklığı her modun kendi okuma yolunda kalır.

use crate::gpu::{detect_gpu, read_gpu_data, GpuBackend, GpuState};
use crate::sensors::{find_rapl_path, CpuUsage, EnergyMeter, MIN_ENERGY_WINDOW};
use crate::types::GpuData;
use std::time::{Duration, Instant};
use sysinfo::System;

/// Diferansiyel metriklerin (Δenerji/Δt, CPU%) ilk karede 0 gelmemesi için
/// taban örnek ile ilk okuma arasındaki sabit bekleme.
/// RAPL sayacı ~1 ms'de güncellenir; 30 ms'lik fark gerçek bir ölçümdür.
pub(crate) const SENSOR_PRIME_DELAY: Duration = Duration::from_millis(30);

/// Ara okuma aralığının üst sınırı: enerji sayaçları (RAPL ~10 dk'da tur atabilir)
/// ve NVML süreç örnekleri (~2 sn ritim) ekran aralığından bağımsız toplanır.
pub(crate) const COUNTER_POLL_INTERVAL: Duration = Duration::from_secs(1);

const CPU_MAX_WATTS: f32 = 1000.0;

pub(crate) struct Sample {
    /// Geçerli CPU paket ölçümü yoksa `None`.
    pub(crate) cpu_watt: Option<f32>,
    pub(crate) cpu_percent: u32,
    pub(crate) ram_used_mb: u32,
    pub(crate) ram_total_mb: u32,
    pub(crate) gpu: GpuData,
}

pub(crate) struct Sampler {
    sys: System,
    cpu_energy: Option<EnergyMeter>,
    cpu_usage: CpuUsage,
    gpu_backend: GpuBackend,
    gpu_state: GpuState,
    baseline_at: Instant,
    gpu_baseline_at: Instant,
}

impl Sampler {
    /// Sensörleri tespit eder ve taban örnekleri alır. İlk `read()` çağrısından
    /// önce `prime_remaining()` kadar beklenmelidir.
    pub(crate) fn new() -> Self {
        // CPU tabanı önce alınır; GPU tespiti (NVML init) priming süresiyle örtüşür.
        let cpu_energy = find_rapl_path().map(|p| EnergyMeter::new(p, CPU_MAX_WATTS));
        let cpu_usage = CpuUsage::new();
        let baseline_at = Instant::now();
        let gpu_backend = detect_gpu();
        let gpu_state = GpuState::new(&gpu_backend);
        // GPU enerji tabanı (Intel) tespitten sonra alınır; onun penceresi de dolmalı.
        let gpu_baseline_at = Instant::now();
        Self {
            sys: System::new(),
            cpu_energy,
            cpu_usage,
            gpu_backend,
            gpu_state,
            baseline_at,
            gpu_baseline_at,
        }
    }

    /// İlk `read()` öncesi beklenecek kalan priming süresi.
    pub(crate) fn prime_remaining(&self) -> Duration {
        let cpu = SENSOR_PRIME_DELAY.saturating_sub(self.baseline_at.elapsed());
        let gpu = (MIN_ENERGY_WINDOW + Duration::from_millis(5))
            .saturating_sub(self.gpu_baseline_at.elapsed());
        cpu.max(gpu)
    }

    #[cfg(feature = "gui")]
    pub(crate) fn gpu_backend(&self) -> &GpuBackend {
        &self.gpu_backend
    }

    #[cfg(debug_assertions)]
    pub(crate) fn cpu_energy_path(&self) -> Option<&str> {
        self.cpu_energy.as_ref().map(EnergyMeter::path)
    }

    /// Kümülatif enerji sayaçlarını ara okumayla biriktirir (taşmaya karşı).
    pub(crate) fn poll_counters(&mut self) {
        if let Some(meter) = &mut self.cpu_energy {
            meter.poll();
        }
        self.gpu_state.poll_counters(&self.gpu_backend);
    }

    pub(crate) fn read(&mut self) -> Sample {
        let cpu_watt = self.cpu_energy.as_mut().and_then(EnergyMeter::take_watts);
        let gpu = read_gpu_data(&self.gpu_backend, &mut self.gpu_state);

        self.sys.refresh_memory();
        Sample {
            cpu_watt,
            cpu_percent: self.cpu_usage.sample(),
            ram_used_mb: (self.sys.used_memory() / 1_048_576) as u32,
            ram_total_mb: (self.sys.total_memory() / 1_048_576) as u32,
            gpu,
        }
    }
}

/// `duration` boyunca uyur; arada en geç `COUNTER_POLL_INTERVAL`'da bir sayaçları okur.
pub(crate) async fn sleep_polling(sampler: &mut Sampler, duration: Duration) {
    let mut remaining = duration;
    while !remaining.is_zero() {
        let step = remaining.min(COUNTER_POLL_INTERVAL);
        tokio::time::sleep(step).await;
        remaining -= step;
        if !remaining.is_zero() {
            sampler.poll_counters();
        }
    }
}
