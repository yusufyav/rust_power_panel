use std::fs;
use std::path::Path;
use std::time::Instant;

pub(crate) fn read_u64(path: &str) -> Result<u64, std::io::Error> {
    let s = fs::read_to_string(path)?;
    s.trim()
        .parse::<u64>()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

pub(crate) fn find_rapl_path() -> Option<&'static str> {
    const CANDIDATES: &[&str] = &[
        "/sys/class/powercap/intel-rapl:0/energy_uj",
        "/sys/class/powercap/intel-rapl/intel-rapl:0/energy_uj",
        "/sys/class/powercap/amd-energy-pkg/energy_uj",
        "/sys/class/powercap/amd_energy/energy1_input",
    ];
    CANDIDATES
        .iter()
        .copied()
        .find(|&p| fs::metadata(p).is_ok())
}

pub(crate) fn detect_cpu_temp_path() -> Option<String> {
    let base = "/sys/class/hwmon";
    let Ok(entries) = fs::read_dir(base) else {
        return None;
    };

    let mut best_path = None;
    let mut best_score = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(name) = fs::read_to_string(path.join("name")) {
            let name = name.trim().to_lowercase();

            let score = match name.as_str() {
                "k10temp" => 100,
                "coretemp" => 95,
                "zenpower" => 90,
                "asusec" => 85,
                "nct6775" | "nct6687" => 80,
                "acpitz" => 50,
                "asus" | "wmi" => 40,
                _ => continue,
            };

            if score > best_score {
                let mut target_file = path.join("temp1_input");

                for i in 1..=10 {
                    let label_path = path.join(format!("temp{}_label", i));
                    if let Ok(label) = fs::read_to_string(&label_path) {
                        let label_lower = label.trim().to_lowercase();
                        if label_lower.contains("tdie")
                            || label_lower.contains("tctl")
                            || label_lower.contains("package id")
                            || label_lower.contains("cpu")
                        {
                            target_file = path.join(format!("temp{}_input", i));
                            break;
                        }
                    }
                }

                if fs::metadata(&target_file).is_ok() {
                    best_path = Some(target_file.to_string_lossy().into_owned());
                    best_score = score;
                }
            }
        }
    }

    best_path
}

/// Kümülatif enerji sayacından (RAPL `energy_uj`, hwmon `energy1_input`) ortalama güç.
///
/// Sayaç başa döndüğünde fark `max_energy_range_uj` ile düzeltilir. Uzun ekran
/// aralıklarında sayacın birden fazla tur atmaması için `poll()` sık çağrılıp
/// enerji pencere boyunca biriktirilir; `take_watts()` pencerenin ortalamasını verir.
/// RAPL ~1 ms'de güncellenir; bundan kısa pencere anlamlı fark vermez.
pub(crate) const MIN_ENERGY_WINDOW: std::time::Duration = std::time::Duration::from_millis(10);

pub(crate) struct EnergyMeter {
    path: String,
    max_range_uj: Option<u64>,
    /// Son başarılı okuma: (sayaç değeri, zaman). Biriken enerji bu tabana göre.
    last: Option<(u64, Instant)>,
    acc_uj: u64,
    /// Biriken enerjinin başladığı an — daima bir başarılı okuma anıdır.
    window_start: Instant,
    max_watts: f32,
}

impl EnergyMeter {
    pub(crate) fn new(path: impl Into<String>, max_watts: f32) -> Self {
        let path = path.into();
        let max_range_uj = Path::new(&path)
            .parent()
            .and_then(|dir| read_u64(&dir.join("max_energy_range_uj").to_string_lossy()).ok())
            .filter(|&r| r > 0);
        let mut meter = Self {
            path,
            max_range_uj,
            last: None,
            acc_uj: 0,
            window_start: Instant::now(),
            max_watts,
        };
        meter.poll();
        meter
    }

    #[cfg(debug_assertions)]
    pub(crate) fn path(&self) -> &str {
        &self.path
    }

    /// Sayacı okuyup farkı biriktirir. Başarılı okumanın zamanını döndürür.
    pub(crate) fn poll(&mut self) -> Option<Instant> {
        let current = read_u64(&self.path).ok()?;
        let now = Instant::now();
        match self.last {
            Some((prev, prev_t)) => {
                let d = self.delta(prev, current);
                let dt = now.duration_since(prev_t).as_secs_f64();
                // Normal artış her zaman kabul edilir: art arda çok yakın iki okuma bir
                // donanım güncellemesinin iki yanına düşerse anlık oran yüksek görünebilir.
                // Makullük yalnız sayaç geri gittiğinde (taşma mı sıfırlama mı) sınanır.
                if current >= prev || plausible(d, dt, self.max_watts) {
                    self.acc_uj = self.acc_uj.saturating_add(d);
                } else {
                    // Sayaç haricen sıfırlandı: tabanı yenile, sahte enerjiyi
                    // ortalamaya katmamak için pencereyi baştan başlat.
                    self.acc_uj = 0;
                    self.window_start = now;
                }
            }
            // İlk başarılı okuma taban örnektir; pencere buradan başlar.
            None => self.window_start = now,
        }
        self.last = Some((current, now));
        Some(now)
    }

    fn delta(&self, prev: u64, current: u64) -> u64 {
        if current >= prev {
            current - prev
        } else if let Some(range) = self.max_range_uj {
            range.saturating_sub(prev).saturating_add(current)
        } else {
            // Aralığı bilinmeyen sayaç sıfırlanmış kabul edilir.
            current
        }
    }

    /// Son çağrıdan bu yana ortalama güç (W). Bu çağrıdaki okuma başarısızsa
    /// `None` döner ve birikim korunur; sonraki başarılı okuma aradaki süreyi kapsar.
    pub(crate) fn take_watts(&mut self) -> Option<f32> {
        let now = self.poll()?;
        let elapsed = now.duration_since(self.window_start).as_secs_f64();
        if elapsed < MIN_ENERGY_WINDOW.as_secs_f64() {
            return None;
        }
        let watts = (self.acc_uj as f64 / elapsed / 1_000_000.0) as f32;
        self.acc_uj = 0;
        self.window_start = now;
        (watts.is_finite() && watts <= self.max_watts).then_some(watts)
    }
}

/// Bir okuma aralığındaki enerji farkı fiziksel olarak mümkün mü?
fn plausible(delta_uj: u64, dt_secs: f64, max_watts: f32) -> bool {
    dt_secs <= 0.0 || delta_uj as f64 / dt_secs / 1_000_000.0 <= max_watts as f64
}

/// `/proc/stat` üzerinden toplam CPU kullanımı. sysinfo'nun 200 ms alt sınırı
/// olmadığından `--interval 0.1` ile de her karede yeni değer üretir.
pub(crate) struct CpuUsage {
    prev: Option<(u64, u64)>, // (idle, total)
    last_percent: u32,
}

impl CpuUsage {
    pub(crate) fn new() -> Self {
        Self {
            prev: read_proc_stat_cpu(),
            last_percent: 0,
        }
    }

    pub(crate) fn sample(&mut self) -> u32 {
        let Some((idle, total)) = read_proc_stat_cpu() else {
            return self.last_percent;
        };
        if let Some((prev_idle, prev_total)) = self.prev {
            let d_total = total.saturating_sub(prev_total);
            let d_idle = idle.saturating_sub(prev_idle);
            if d_total > 0 {
                let busy = d_total.saturating_sub(d_idle);
                self.last_percent = ((busy as f64 / d_total as f64) * 100.0).round() as u32;
            }
        }
        self.prev = Some((idle, total));
        self.last_percent
    }
}

fn read_proc_stat_cpu() -> Option<(u64, u64)> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().next()?;
    let mut fields = line.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // user nice system idle iowait irq softirq steal (guest/guest_nice zaten user/nice içinde)
    let vals: Vec<u64> = fields.take(8).filter_map(|v| v.parse().ok()).collect();
    if vals.len() < 4 {
        return None;
    }
    let idle = vals[3] + vals.get(4).copied().unwrap_or(0);
    let total = vals.iter().sum();
    Some((idle, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter(max_range_uj: Option<u64>) -> EnergyMeter {
        EnergyMeter {
            path: String::new(),
            max_range_uj,
            last: None,
            acc_uj: 0,
            window_start: Instant::now(),
            max_watts: 1000.0,
        }
    }

    #[test]
    fn energy_delta_normal() {
        assert_eq!(meter(Some(1_000)).delta(100, 250), 150);
    }

    #[test]
    fn energy_delta_wraps_with_range() {
        // 900 → (taşma) → 50, aralık 1000: 100 + 50
        assert_eq!(meter(Some(1_000)).delta(900, 50), 150);
    }

    #[test]
    fn reset_like_jump_is_rejected() {
        // 1 sn'de 5000 J → 5000 W: 1000 W sınırını aşar, sıfırlama/bozuk değer sayılır.
        assert!(!plausible(5_000_000_000, 1.0, 1000.0));
        assert!(plausible(50_000_000, 1.0, 1000.0));
    }

    #[test]
    fn energy_delta_without_range_treats_as_reset() {
        assert_eq!(meter(None).delta(900, 50), 50);
    }
}
