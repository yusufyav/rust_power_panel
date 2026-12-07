use crate::gpu::{PROC_DROP_AFTER, PROC_STALE_AFTER};
use std::time::Instant;

#[derive(Debug, Default, Clone)]
pub(crate) struct MediaInfo {
    pub(crate) media_procs: Vec<(String, u32, u32, u32)>, // (name, dec%, enc%, gfx%)
}

/// Media (DEC/ENC/GFX) kullanan süreç. `pid` yalnız PID bazlı kaynaklarda (NVML) dolu;
/// fdinfo kaynakları client-id bazlı olduğundan `None`.
#[derive(Debug, Clone)]
pub(crate) struct MediaProc {
    pub(crate) pid: Option<u32>,
    pub(crate) name: String,
    pub(crate) dec: u32,
    pub(crate) enc: u32,
    pub(crate) gfx: u32,
    /// Ölçümün yapıldığı an (NVML). Yaş gösterim anında hesaplanır: eskiyse soluk, çok
    /// eskiyse gizli. `None`: anlık kaynak (fdinfo), bayatlık uygulanmaz.
    pub(crate) measured_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub(crate) struct ComputeProc {
    pub(crate) pid: u32,
    pub(crate) name: String,
    pub(crate) sm: u32,
    pub(crate) measured_at: Option<Instant>,
}

impl MediaInfo {
    pub(crate) fn into_media_procs(self) -> Vec<MediaProc> {
        self.media_procs
            .into_iter()
            .map(|(name, dec, enc, gfx)| MediaProc {
                pid: None,
                name,
                dec,
                enc,
                gfx,
                measured_at: None,
            })
            .collect()
    }
}

#[derive(Default)]
pub(crate) struct GpuData {
    pub(crate) temp: f32,
    pub(crate) watt: f32,
    /// GPU gücü CPU paket gücünün alt alanı (Intel RAPL uncore) ise true;
    /// toplamda iki kez sayılmaz.
    pub(crate) watt_in_cpu_package: bool,
    pub(crate) media_procs: Vec<MediaProc>,
    pub(crate) compute_procs: Vec<ComputeProc>,
    pub(crate) kind: GpuKind,
    pub(crate) vram_used_mb: u32,
    pub(crate) vram_total_mb: u32,
    pub(crate) gfx_percent: u32,
}

#[cfg(feature = "gui")]
#[derive(Clone, Default)]
pub(crate) struct SensorData {
    /// Worker her yayımda artırır; GUI yeni veri olup olmadığını buna bakarak anlar.
    pub(crate) seq: u64,
    pub(crate) cpu_temp: f32,
    pub(crate) cpu_watt: f32,
    /// CPU paket ölçümü geçerli mi (değilse `cpu_watt` 0 gösterilir).
    pub(crate) cpu_watt_valid: bool,
    pub(crate) gpu_temp: f32,
    pub(crate) gpu_watt: f32,
    pub(crate) gpu_watt_in_cpu_package: bool,
    pub(crate) media_procs: Vec<MediaProc>,
    pub(crate) compute_procs: Vec<ComputeProc>,
    pub(crate) gpu_kind: GpuKind,
    pub(crate) vram_used_mb: u32,
    pub(crate) vram_total_mb: u32,
    pub(crate) gpu_gfx_percent: u32,
    pub(crate) cpu_percent: u32,
    pub(crate) ram_used_mb: u32,
    pub(crate) ram_total_mb: u32,
}

#[cfg(feature = "gui")]
impl SensorData {
    pub(crate) fn total_watt(&self) -> f32 {
        let cpu = self.cpu_watt_valid.then_some(self.cpu_watt);
        total_watt(cpu, self.gpu_watt, self.gpu_watt_in_cpu_package)
    }
}

/// Toplam güç. GPU gücü CPU paketine dahilse (uncore) yalnız paket ölçümü geçerliyken
/// tekrar sayılmaz; paket okunamıyorsa GPU gücü toplamda kalır.
pub(crate) fn total_watt(cpu_watt: Option<f32>, gpu_watt: f32, gpu_in_cpu_package: bool) -> f32 {
    match cpu_watt {
        Some(cpu) if gpu_in_cpu_package => cpu,
        Some(cpu) => cpu + gpu_watt,
        None => gpu_watt,
    }
}

#[derive(Clone, Default, PartialEq)]
pub(crate) enum GpuKind {
    #[default]
    Unknown,
    Nvidia,
    Amd,
    Intel,
}

pub(crate) struct CombinedProc {
    pub(crate) name: String,
    pub(crate) gfx: Option<u32>,
    pub(crate) dec: Option<u32>,
    pub(crate) enc: Option<u32>,
    pub(crate) sm: Option<u32>,
    pub(crate) stale: bool,
}

impl CombinedProc {
    pub(crate) fn from_gpu(gpu: &GpuData) -> Vec<Self> {
        Self::from_processes(&gpu.media_procs, &gpu.compute_procs)
    }

    #[cfg(feature = "gui")]
    pub(crate) fn from_sensor(data: &SensorData) -> Vec<Self> {
        Self::from_processes(&data.media_procs, &data.compute_procs)
    }

    /// Gösterim anında yaş değerlendirilir: `PROC_DROP_AFTER`'dan eski ölçüm gizlenir,
    /// `PROC_STALE_AFTER`'dan eski ölçüm bayat (soluk) işaretlenir.
    fn from_processes(media_procs: &[MediaProc], compute_procs: &[ComputeProc]) -> Vec<Self> {
        // Tracker ile aynı kural: süreç artık yoksa yalnız taze ölçümü gösterilir. Uzun
        // gösterim aralığında son yayımlanan liste yeniden çizilirken de geçerli olsun.
        let age_state = |at: Option<Instant>, pid: Option<u32>| -> Option<bool> {
            match at.map(|t| t.elapsed()) {
                Some(age) if age > PROC_DROP_AFTER => None,
                Some(age) if age > PROC_STALE_AFTER => {
                    let gone = pid
                        .is_some_and(|p| !std::path::Path::new(&format!("/proc/{}", p)).exists());
                    (!gone).then_some(true)
                }
                Some(_) | None => Some(false),
            }
        };
        let mut combined: Vec<(Option<u32>, Self)> = Vec::new();
        for m in media_procs {
            let Some(stale) = age_state(m.measured_at, m.pid) else {
                continue;
            };
            combined.push((
                m.pid,
                Self {
                    name: m.name.clone(),
                    gfx: positive(m.gfx),
                    dec: positive(m.dec),
                    enc: positive(m.enc),
                    sm: None,
                    stale,
                },
            ));
        }
        for c in compute_procs {
            let Some(stale) = age_state(c.measured_at, Some(c.pid)) else {
                continue;
            };
            let sm = positive(c.sm);
            // Aynı adlı farklı süreçler karışmasın diye yalnız PID eşleşmesiyle birleştir.
            if let Some((_, entry)) = combined.iter_mut().find(|(pid, _)| *pid == Some(c.pid)) {
                entry.sm = sm;
                entry.stale |= stale;
            } else {
                combined.push((
                    Some(c.pid),
                    Self {
                        name: c.name.clone(),
                        gfx: None,
                        dec: None,
                        enc: None,
                        sm,
                        stale,
                    },
                ));
            }
        }
        // Taze ölçümler üstte, bayatlar altta; sort_by_key kararlıdır, grup içi sıra korunur.
        combined.sort_by_key(|(_, p)| p.stale);
        combined.into_iter().map(|(_, p)| p).collect()
    }
}

pub(crate) fn usage_percent(used: u32, total: u32) -> u32 {
    used.saturating_mul(100).checked_div(total).unwrap_or(0)
}

fn positive(value: u32) -> Option<u32> {
    (value > 0).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_name_different_pid_not_merged() {
        let media = vec![MediaProc {
            pid: Some(1),
            name: "chrome".into(),
            dec: 30,
            enc: 0,
            gfx: 0,
            measured_at: None,
        }];
        let compute = vec![ComputeProc {
            pid: 2,
            name: "chrome".into(),
            sm: 40,
            measured_at: None,
        }];
        let c = CombinedProc::from_processes(&media, &compute);
        assert_eq!(c.len(), 2);
        assert_eq!((c[0].dec, c[0].sm), (Some(30), None));
        assert_eq!((c[1].dec, c[1].sm), (None, Some(40)));
    }

    #[test]
    fn stale_rows_sorted_below_fresh_keeping_order() {
        let now = Instant::now();
        let old = now - std::time::Duration::from_secs(5); // bayat (2 sn < yaş < 10 sn)
                                                           // pid: None → /proc durumundan bağımsız (bayat satır süreç yok diye elenmez).
        let mp = |name: &str, dec, at| MediaProc {
            pid: None,
            name: name.into(),
            dec,
            enc: 0,
            gfx: 0,
            measured_at: Some(at),
        };
        let media = vec![
            mp("bayat-a", 40, old),
            mp("taze-a", 30, now),
            mp("bayat-b", 20, old),
            mp("taze-b", 10, now),
        ];
        let names: Vec<String> = CombinedProc::from_processes(&media, &[])
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["taze-a", "taze-b", "bayat-a", "bayat-b"]);
    }

    #[test]
    fn same_pid_merged() {
        let media = vec![MediaProc {
            pid: Some(7),
            name: "ffmpeg".into(),
            dec: 0,
            enc: 16,
            gfx: 0,
            measured_at: None,
        }];
        let compute = vec![ComputeProc {
            pid: 7,
            name: "ffmpeg".into(),
            sm: 12,
            measured_at: None,
        }];
        let c = CombinedProc::from_processes(&media, &compute);
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].enc, c[0].sm), (Some(16), Some(12)));
    }

    #[test]
    fn uncore_not_double_counted() {
        assert_eq!(total_watt(Some(40.0), 8.0, true), 40.0);
        assert_eq!(total_watt(Some(40.0), 8.0, false), 48.0);
        // Paket okunamıyorsa iGPU gücü toplamdan düşmez.
        assert_eq!(total_watt(None, 8.0, true), 8.0);
    }
}
