mod detect;
pub(crate) mod fdinfo;
mod nvml_procs;

pub(crate) use detect::detect_gpu;
pub(crate) use fdinfo::{FdInfoTracker, IntelFdInfoTracker};
use nvml_procs::{NvmlProcTracker, ProcSample};
pub(crate) use nvml_procs::{DROP_AFTER as PROC_DROP_AFTER, STALE_AFTER as PROC_STALE_AFTER};

use crate::sensors::{read_u64, EnergyMeter};
use crate::types::{ComputeProc, GpuData, GpuKind, MediaProc};
use nvml_wrapper::Nvml;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::{Duration, Instant};

pub(crate) enum GpuBackend {
    Nvidia(Box<Nvml>),
    Amd {
        hwmon_path: String,
        pdev: String,
        vcn_instances: u32,
        device_path: String,
    },
    // Intel GPU (i915/xe sürücüsü)
    // Güç: kartın hwmon energy1_input'u (ayrık Arc) veya RAPL uncore (yalnız entegre iGPU)
    // Sıcaklık: kartın hwmon temp1_input'u (kernel 6.10+ ile bazı kartlarda)
    Intel {
        pdev: String,
        hwmon_path: Option<String>,
        power: Option<IntelPower>,
    },
    None,
}

pub(crate) enum IntelPower {
    /// Kartın kendi hwmon enerji sayacı (µJ).
    Hwmon(String),
    /// RAPL uncore alanı (µJ) — CPU paketinin alt alanı.
    RaplUncore(String),
}

/// NVML süreç sorgusunun ekran aralığından bağımsız asgari sıklığı.
const NVML_PROC_POLL: Duration = Duration::from_secs(1);

fn wall_now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

/// `/proc/<pid>/stat` başlangıç zamanı (alan 22, boot'tan beri tik): PID yeniden kullanımını ayırır.
fn process_start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // comm parantez içinde boşluk içerebilir; alanlar son ')' sonrasından sayılır (alan 3 = 0. indeks).
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

/// NVML süreç kullanımını okuyup donanımdan bağımsız tracker'a verir.
struct NvmlProcPoller {
    tracker: NvmlProcTracker,
    last_poll: Option<Instant>,
    /// Önceki sorgudan dönen en büyük zaman damgası (lastSeenTimeStamp).
    cursor: u64,
    /// Monoton saatin başlangıcı (tracker'a µs olarak verilir).
    base: Instant,
    /// İzlenen PID'lerin başlangıç zamanı.
    starts: HashMap<u32, u64>,
    /// İmleç gerçek bir NVML örneğine kuruldu mu (kurulmadan sorgu tampon ortalaması verir).
    primed: bool,
}

/// Açılışta tampondaki en yeni örneğin bu kadar gerisinden sorgulanır: NVML süreç başına
/// ~1 sn'de bir örnek verdiğinden, başka bir sürecin örneği önde olsa da decoder'ın son
/// örneği pencereye girer. Değer bu pencerenin gerçek ortalamasıdır.
const NVML_STARTUP_WINDOW: Duration = Duration::from_secs(2);

impl NvmlProcPoller {
    fn new(dev: &nvml_wrapper::Device) -> Self {
        let now = Instant::now();
        let mut p = Self {
            tracker: NvmlProcTracker::default(),
            last_poll: None,
            cursor: 0,
            // Monoton saat başlangıcı geçmişe alınır: açılışta gecikmesi bu süreden uzun
            // örneklerin yaşı 0'a kırpılmaz (gecikme doğru hesaplanır).
            base: now.checked_sub(Duration::from_secs(3600)).unwrap_or(now),
            starts: HashMap::new(),
            primed: false,
        };
        p.prime(dev);
        p.last_poll = Some(Instant::now());
        p
    }

    /// lastSeenTimeStamp=0 tüm tamponun ortalamasını verir ("şimdiki" ölçüm değil); yalnız
    /// en yeni örneğin zamanını (T) öğrenmek için kullanılır. Ardından T − NVML_STARTUP_WINDOW
    /// penceresi sorgulanır; değer o pencerenin gerçek ölçümüdür ve ilk karede gösterilir.
    /// Başarısız olursa sonraki turda yeniden denenir; o zamana kadar değer gösterilmez.
    fn prime(&mut self, dev: &nvml_wrapper::Device) {
        if let Ok(v) = dev.process_utilization_stats(Some(0)) {
            if let Some(newest) = v.iter().map(|x| x.timestamp).max() {
                self.cursor = newest.saturating_sub(NVML_STARTUP_WINDOW.as_micros() as u64);
                self.primed = true;
                self.poll(dev);
            }
        }
    }

    fn mono_us(&self) -> u64 {
        self.base.elapsed().as_micros() as u64
    }

    fn poll(&mut self, dev: &nvml_wrapper::Device) {
        if !self.primed {
            self.prime(dev);
            self.last_poll = Some(Instant::now());
            return;
        }
        let wall = wall_now_us();
        // Sistem saati geri alındıysa NVML damgaları imlecin altında kalır; imleç yeniden kurulur.
        if self.cursor > wall + 1_000_000 {
            self.cursor = wall.saturating_sub(1_000_000);
        }
        // nvml.h: lastSeenTimeStamp önceki sorgunun zaman damgası olursa değerler "önceki
        // sorgudan beri"ki kullanımdır (pmon ile aynı); 0 tüm tamponun ortalamasıdır.
        // İmlecin 1 µs gerisinden sorgulanır: imleçle aynı damgalı geç örnek de alınır.
        // NOT_FOUND: o pencerede kullanımı olan süreç yok.
        let buffer: Vec<ProcSample> =
            match dev.process_utilization_stats(Some(self.cursor.saturating_sub(1))) {
                Ok(v) => v
                    .iter()
                    .map(|x| ProcSample {
                        pid: x.pid,
                        ts: x.timestamp,
                        dec: x.dec_util,
                        enc: x.enc_util,
                        sm: x.sm_util,
                    })
                    .collect(),
                Err(_) => Vec::new(),
            };
        if let Some(max_ts) = buffer.iter().map(|s| s.ts).max() {
            self.cursor = self.cursor.max(max_ts);
        }

        // PID yeniden kullanımı: başlangıç zamanı değiştiyse eski ölçüm başka sürece aittir.
        let mut pids = self.tracker.pids();
        pids.extend(buffer.iter().map(|s| s.pid));
        let mut current: HashMap<u32, u64> = HashMap::new();
        for pid in pids {
            if let Some(st) = process_start_time(pid) {
                if self.starts.get(&pid).is_some_and(|old| *old != st) {
                    self.tracker.forget(pid);
                }
                current.insert(pid, st);
            }
        }
        self.starts = current;

        let mono = self.mono_us();
        let starts = &self.starts;
        self.tracker
            .ingest(&buffer, wall, mono, |pid| starts.contains_key(&pid));
        self.last_poll = Some(Instant::now());
    }

    fn poll_if_due(&mut self, dev: &nvml_wrapper::Device) {
        if self.last_poll.is_none_or(|t| t.elapsed() >= NVML_PROC_POLL) {
            self.poll(dev);
        }
    }

    /// Ölçüm anını (monoton µs) `Instant`'a çevirir; gösterimde yaş buradan hesaplanır.
    fn measured_at(&self, mono_us: u64) -> Instant {
        self.base + Duration::from_micros(mono_us)
    }
}

const INTEL_UNCORE_MAX_WATTS: f32 = 100.0;
const INTEL_DGPU_MAX_WATTS: f32 = 500.0;

/// GPU okumaları arasında taşınan durum (enerji sayacı, fdinfo önceki örnekleri,
/// NVML son görülen örnek zamanı).
pub(crate) struct GpuState {
    intel_energy: Option<EnergyMeter>,
    amd_fdinfo: Option<FdInfoTracker>,
    intel_fdinfo: Option<IntelFdInfoTracker>,
    nvml_procs: Option<NvmlProcPoller>,
}

impl GpuState {
    pub(crate) fn new(backend: &GpuBackend) -> Self {
        let mut state = Self {
            intel_energy: None,
            amd_fdinfo: None,
            intel_fdinfo: None,
            nvml_procs: None,
        };
        match backend {
            GpuBackend::Nvidia(nvml) => {
                if let Ok(dev) = nvml.device_by_index(0) {
                    state.nvml_procs = Some(NvmlProcPoller::new(&dev));
                }
            }
            GpuBackend::Amd {
                pdev,
                vcn_instances,
                ..
            } => state.amd_fdinfo = Some(FdInfoTracker::new(pdev.clone(), *vcn_instances)),
            GpuBackend::Intel { pdev, power, .. } => {
                state.intel_energy = match power {
                    Some(IntelPower::Hwmon(p)) => Some(EnergyMeter::new(p, INTEL_DGPU_MAX_WATTS)),
                    Some(IntelPower::RaplUncore(p)) => {
                        Some(EnergyMeter::new(p, INTEL_UNCORE_MAX_WATTS))
                    }
                    None => None,
                };
                state.intel_fdinfo = Some(IntelFdInfoTracker::new(pdev.clone()));
            }
            GpuBackend::None => {}
        }
        state
    }

    /// Ara okumalar: enerji sayacını biriktirir (taşmaya karşı), NVML süreç
    /// örneklerini ekran aralığından bağımsız ~1 sn'de bir toplar.
    pub(crate) fn poll_counters(&mut self, backend: &GpuBackend) {
        if let Some(meter) = &mut self.intel_energy {
            meter.poll();
        }
        if let (GpuBackend::Nvidia(nvml), Some(tracker)) = (backend, &mut self.nvml_procs) {
            if let Ok(dev) = nvml.device_by_index(0) {
                tracker.poll_if_due(&dev);
            }
        }
    }
}

fn process_name(pid: u32) -> String {
    fs::read_to_string(format!("/proc/{}/comm", pid))
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("pid:{}", pid))
}

pub(crate) fn read_gpu_data(gpu_backend: &GpuBackend, state: &mut GpuState) -> GpuData {
    let mut data = GpuData::default();

    match gpu_backend {
        GpuBackend::Nvidia(nvml) => {
            data.kind = GpuKind::Nvidia;
            if let Ok(dev) = nvml.device_by_index(0) {
                data.watt = dev.power_usage().unwrap_or(0) as f32 / 1000.0;
                data.temp = dev
                    .temperature(nvml_wrapper::enum_wrappers::device::TemperatureSensor::Gpu)
                    .unwrap_or(0) as f32;

                if let Ok(mem) = dev.memory_info() {
                    data.vram_used_mb = (mem.used / 1_048_576) as u32;
                    data.vram_total_mb = (mem.total / 1_048_576) as u32;
                }

                // CUDA processes: running_compute_processes is CUDA-specific (not graphics/WebGPU)
                let cuda_pids: HashSet<u32> = dev
                    .running_compute_processes()
                    .map(|v| v.into_iter().map(|p| p.pid).collect())
                    .unwrap_or_default();

                // Primary GPU utilization: nvmlDeviceGetUtilizationRates — same API as nvidia-smi/nvidia-settings
                if let Ok(util) = dev.utilization_rates() {
                    data.gfx_percent = util.gpu;
                }

                // Süreç örnekleri: her tam okumada da güncelle, tutulan önbellekten oku.
                // Süreç ölçümleri tek takvimle (~1 sn pencere) toplanır; tam okuma yalnız
                // zamanı geldiyse sorgular, böylece pencere bölünmez.
                let mut codec_map: HashMap<u32, (u32, u32, Instant)> = HashMap::new();
                let mut sm_by_pid: HashMap<u32, (u32, Instant)> = HashMap::new();
                if let Some(poller) = &mut state.nvml_procs {
                    poller.poll_if_due(&dev);
                    for r in poller.tracker.rows() {
                        let at = poller.measured_at(r.measured_mono_us);
                        if r.dec > 0 || r.enc > 0 {
                            codec_map.insert(r.pid, (r.dec, r.enc, at));
                        }
                        if r.sm > 0 {
                            sm_by_pid.insert(r.pid, (r.sm, at));
                        }
                    }
                }

                // Codec → media_procs (DEC/ENC), independent of CUDA
                for (pid, (dec, enc, at)) in codec_map {
                    data.media_procs.push(MediaProc {
                        pid: Some(pid),
                        name: process_name(pid),
                        dec,
                        enc,
                        gfx: 0,
                        measured_at: Some(at),
                    });
                }
                data.media_procs
                    .sort_by_key(|p| std::cmp::Reverse(p.dec + p.enc));
                // CUDA → compute_procs: only show processes with active SM%
                for pid in &cuda_pids {
                    let Some(&(sm, at)) = sm_by_pid.get(pid) else {
                        continue;
                    };
                    data.compute_procs.push(ComputeProc {
                        pid: *pid,
                        name: process_name(*pid),
                        sm,
                        measured_at: Some(at),
                    });
                }
                data.compute_procs.sort_by_key(|p| std::cmp::Reverse(p.sm));
            }
        }
        GpuBackend::Amd {
            hwmon_path,
            device_path,
            ..
        } => {
            data.kind = GpuKind::Amd;
            if let Ok(v) = read_u64(&format!("{}/temp1_input", hwmon_path)) {
                data.temp = v as f32 / 1000.0;
            }
            if let Ok(v) = read_u64(&format!("{}/power1_average", hwmon_path)) {
                data.watt = v as f32 / 1_000_000.0;
            }
            if let Ok(used) = read_u64(&format!("{}/mem_info_vram_used", device_path)) {
                data.vram_used_mb = (used / 1_048_576) as u32;
            }
            if let Ok(total) = read_u64(&format!("{}/mem_info_vram_total", device_path)) {
                data.vram_total_mb = (total / 1_048_576) as u32;
            }
            if let Ok(gfx) = read_u64(&format!("{}/gpu_busy_percent", device_path)) {
                data.gfx_percent = gfx as u32;
            }
            if let Some(tracker) = &mut state.amd_fdinfo {
                data.media_procs = tracker.sample().into_media_procs();
            }
        }
        GpuBackend::Intel {
            hwmon_path, power, ..
        } => {
            data.kind = GpuKind::Intel;
            if let Some(ref path) = hwmon_path {
                if let Ok(v) = read_u64(&format!("{}/temp1_input", path)) {
                    data.temp = v as f32 / 1000.0;
                }
            }

            data.watt_in_cpu_package = matches!(power, Some(IntelPower::RaplUncore(_)));
            if let Some(meter) = &mut state.intel_energy {
                data.watt = meter.take_watts().unwrap_or(0.0);
            }

            if let Some(tracker) = &mut state.intel_fdinfo {
                data.media_procs = tracker.sample().into_media_procs();
            }
        }
        GpuBackend::None => {}
    }

    data
}
