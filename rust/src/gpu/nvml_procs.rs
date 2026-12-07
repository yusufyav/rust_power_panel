//! NVML süreç başına kullanım (DEC/ENC/SM) takibi — donanımdan bağımsız mantık.
//!
//! NVML davranışı (sürücü 620.85, `nvmlDeviceGetProcessUtilization`, nvml.h + ölçüm):
//! - Dönen değer [lastSeenTimeStamp, şimdi] penceresinde hesaplanır. Önceki sorgunun zaman
//!   damgası verilirse "önceki sorgudan beri"ki kullanım (nvidia-smi pmon ile aynı) gelir;
//!   0 verilirse tüm iç tamponun ortalaması gelir (sabit yükte yavaş tırmanır — yanlış).
//! - Örnek yalnız o pencerede sıfır olmayan kullanımı olan süreç için döner; yoksa
//!   NOT_FOUND. Video çözülürken bile süreç için örneksiz turlar olabiliyor.
//!
//! Gösterim kuralı: her değer gerçek bir NVML örneğidir (PID başına en yeni ölçüm).
//! Ölçümün yaşı `STALE_AFTER`'ı aşarsa bayat (soluk), `DROP_AFTER`'ı aşarsa ya da süreç
//! sonlandıysa satır düşer. Cihaz düzeyi aktiviteden değer türetilmez.
//!
//! Yaş, sistem saatine değil monoton saate dayanır: örnek alındığı anda gecikmesi
//! (duvar saati − NVML zaman damgası) ölçülür ve ölçüm anı monoton saatte
//! `alındığı an − gecikme` olarak saklanır. Sonradan saat geri/ileri alınsa da yaş bozulmaz.

use std::collections::HashMap;
use std::time::Duration;

pub(crate) const STALE_AFTER: Duration = Duration::from_secs(2);
pub(crate) const DROP_AFTER: Duration = Duration::from_secs(10);

/// NVML örneğinin ihtiyaç duyulan alanları.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcSample {
    pub(crate) pid: u32,
    /// NVML zaman damgası (epoch µs, sistem saati).
    pub(crate) ts: u64,
    pub(crate) dec: u32,
    pub(crate) enc: u32,
    pub(crate) sm: u32,
}

/// Ekranda gösterilecek süreç satırı. Bayatlık gösterim anında `measured_mono_us`'tan hesaplanır.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcRow {
    pub(crate) pid: u32,
    pub(crate) dec: u32,
    pub(crate) enc: u32,
    pub(crate) sm: u32,
    /// Ölçümün tahmini anı, monoton saat (µs).
    pub(crate) measured_mono_us: u64,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    sample: ProcSample,
    measured_mono_us: u64,
}

#[derive(Default)]
pub(crate) struct NvmlProcTracker {
    latest: HashMap<u32, Entry>,
    /// Yeniden kullanılan PID için reddedilen zaman damgası sınırı: eski sürece ait
    /// (ts ≤ sınır) örnekler sonraki sorgularda da (imleç−1 tekrarı) yeni sürece yazılmaz.
    reject_until: HashMap<u32, u64>,
}

pub(crate) fn us(d: Duration) -> u64 {
    d.as_micros() as u64
}

pub(crate) fn is_stale(age_us: u64) -> bool {
    age_us > us(STALE_AFTER)
}

impl NvmlProcTracker {
    /// Bir sorgunun sonucunu işler ve düşmesi gereken satırları atar.
    /// `wall_us`: sistem saati (epoch µs), `mono_us`: monoton saat (µs) — ikisi de şimdi.
    /// `alive`: süreç hâlâ var mı (aynı süreç; PID yeniden kullanımı ayrıca `forget` ile).
    pub(crate) fn ingest(
        &mut self,
        buffer: &[ProcSample],
        wall_us: u64,
        mono_us: u64,
        alive: impl Fn(u32) -> bool,
    ) {
        for s in buffer {
            if let Some(&floor) = self.reject_until.get(&s.pid) {
                if s.ts <= floor {
                    continue;
                }
                // Yeni süreçten gerçek bir örnek geldi; sınır artık gereksiz.
                self.reject_until.remove(&s.pid);
            }
            // Aynı damgalı örnek tekrar geldiyse (imleç−1 sorgusu) değeri güncellenir ama
            // ölçüm anı ilk alındığı andaki gibi kalır: tekrar gelmek örneği gençleştirmez.
            if let Some(e) = self.latest.get_mut(&s.pid) {
                if e.sample.ts == s.ts {
                    e.sample = *s;
                    continue;
                }
            }
            // Saat geri alınmışsa (ts > wall) gecikme 0 sayılır.
            let lag = wall_us.saturating_sub(s.ts);
            let measured = mono_us.saturating_sub(lag);
            // Geç gelen daha eski ölçüm daha yeni ölçümün üzerine yazılmaz.
            let newer = self
                .latest
                .get(&s.pid)
                .is_none_or(|e| measured >= e.measured_mono_us);
            if newer {
                self.latest.insert(
                    s.pid,
                    Entry {
                        sample: *s,
                        measured_mono_us: measured,
                    },
                );
            }
        }
        self.reject_until.retain(|pid, _| alive(*pid));
        let drop_us = us(DROP_AFTER);
        self.latest.retain(|pid, e| {
            let age = mono_us.saturating_sub(e.measured_mono_us);
            if age > drop_us {
                return false;
            }
            // Süreç görünmüyorsa (sonlandı ya da hidepid) yalnız taze ölçümü gösterilir.
            alive(*pid) || !is_stale(age)
        });
    }

    /// PID başka bir sürece geçtiyse (yeniden kullanım) eski ölçüm unutulur ve o ölçümün
    /// damgası ve öncesi bu PID için reddedilir (NVML eski örneği tekrar döndürebilir).
    pub(crate) fn forget(&mut self, pid: u32) {
        if let Some(e) = self.latest.remove(&pid) {
            let floor = self.reject_until.entry(pid).or_insert(0);
            *floor = (*floor).max(e.sample.ts);
        }
    }

    /// Canlılığı/başlangıç zamanı izlenmesi gereken PID'ler: ölçümü olanlar ve reddetme
    /// sınırı bekleyenler (sınır, süreç gerçekten sonlanana kadar korunmalı).
    pub(crate) fn pids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self.latest.keys().copied().collect();
        v.extend(
            self.reject_until
                .keys()
                .copied()
                .filter(|p| !self.latest.contains_key(p)),
        );
        v
    }

    pub(crate) fn rows(&self) -> Vec<ProcRow> {
        self.latest
            .values()
            .map(|e| ProcRow {
                pid: e.sample.pid,
                dec: e.sample.dec,
                enc: e.sample.enc,
                sm: e.sample.sm,
                measured_mono_us: e.measured_mono_us,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    const SEC: u64 = 1_000_000;
    const T0: u64 = 1_796_670_000_000_000;

    fn s(pid: u32, ts: u64, dec: u32, sm: u32) -> ProcSample {
        ProcSample {
            pid,
            ts,
            dec,
            enc: 0,
            sm,
        }
    }
    /// Testlerde saat kayması yoksa monoton saat = duvar saati.
    fn ingest(t: &mut NvmlProcTracker, buf: &[ProcSample], now: u64, alive: bool) {
        t.ingest(buf, now, now, |_| alive);
    }
    fn row(t: &NvmlProcTracker, pid: u32) -> Option<ProcRow> {
        t.rows().into_iter().find(|r| r.pid == pid)
    }
    fn stale(t: &NvmlProcTracker, mono_now: u64, pid: u32) -> bool {
        is_stale(mono_now - row(t, pid).unwrap().measured_mono_us)
    }

    #[test]
    fn same_timestamp_revised_value_wins() {
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(1, T0, 0, 38)], T0, true);
        ingest(&mut t, &[s(1, T0, 0, 37)], T0 + SEC / 2, true);
        assert_eq!(row(&t, 1).map(|r| r.sm), Some(37));
    }

    #[test]
    fn late_older_sample_does_not_overwrite_newer() {
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(1, T0 + 5 * SEC, 20, 0)], T0 + 5 * SEC, true);
        ingest(&mut t, &[s(1, T0 + SEC, 3, 0)], T0 + 6 * SEC, true);
        assert_eq!(row(&t, 1).map(|r| r.dec), Some(20));
    }

    #[test]
    fn age_uses_lag_at_receipt() {
        // 3 sn gecikmeyle gelen örnek alındığı an bayat görünür.
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(2, T0, 9, 0)], T0 + 3 * SEC, true);
        assert!(stale(&t, T0 + 3 * SEC, 2));
    }

    #[test]
    fn gap_marks_stale_then_drops() {
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(1, T0, 12, 0)], T0, true);
        ingest(&mut t, &[], T0 + 3 * SEC / 2, true);
        assert!(!stale(&t, T0 + 3 * SEC / 2, 1));
        ingest(&mut t, &[], T0 + 5 * SEC, true);
        assert_eq!(row(&t, 1).map(|r| r.dec), Some(12));
        assert!(stale(&t, T0 + 5 * SEC, 1));
        ingest(&mut t, &[], T0 + 11 * SEC, true);
        assert!(row(&t, 1).is_none());
    }

    #[test]
    fn new_sample_clears_stale() {
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(1, T0, 12, 0)], T0, true);
        ingest(&mut t, &[], T0 + 4 * SEC, true);
        assert!(stale(&t, T0 + 4 * SEC, 1));
        ingest(&mut t, &[s(1, T0 + 4 * SEC, 14, 0)], T0 + 4 * SEC, true);
        assert!(!stale(&t, T0 + 4 * SEC, 1));
        assert_eq!(row(&t, 1).map(|r| r.dec), Some(14));
    }

    #[test]
    fn invisible_process_kept_only_while_fresh() {
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(1, T0, 12, 0)], T0, true);
        ingest(&mut t, &[], T0 + 3 * SEC, false);
        assert!(row(&t, 1).is_none());
        // hidepid: /proc görünmese de taze ölçümü olan satır kalır
        ingest(&mut t, &[s(2, T0 + 3 * SEC, 5, 0)], T0 + 3 * SEC, false);
        assert!(row(&t, 2).is_some());
    }

    #[test]
    fn no_device_derived_hold_for_sm() {
        // Codex bulgusu: eski PID'in SM değeri başka süreç çözerken süresiz kalıyordu.
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(1, T0, 0, 30)], T0, true);
        for k in 1..=11 {
            ingest(&mut t, &[s(2, T0 + k * SEC, 12, 0)], T0 + k * SEC, true);
        }
        assert!(row(&t, 1).is_none());
    }

    #[test]
    fn clock_step_back_does_not_reset_age_or_block_new_samples() {
        // Codex bulgusu: sistem saati 30 sn geri alınırsa yaş sıfırlanmamalı ve
        // daha küçük damgalı yeni örnekler kabul edilmeli.
        let mut t = NvmlProcTracker::default();
        let mono0 = 1_000 * SEC;
        t.ingest(&[s(1, T0, 10, 0)], T0, mono0, |_| true);
        // 3 sn sonra (monoton), saat 30 sn geri: yeni örnek yok → bayat
        t.ingest(&[], T0 - 27 * SEC, mono0 + 3 * SEC, |_| true);
        assert!(is_stale(
            mono0 + 3 * SEC - row(&t, 1).unwrap().measured_mono_us
        ));
        // geri alınmış saatle gelen yeni örnek (daha küçük ts) yine de en yeni ölçümdür
        t.ingest(
            &[s(1, T0 - 27 * SEC, 15, 0)],
            T0 - 27 * SEC,
            mono0 + 3 * SEC,
            |_| true,
        );
        assert_eq!(row(&t, 1).map(|r| r.dec), Some(15));
    }

    #[test]
    fn clock_step_forward_does_not_drop_fresh_row() {
        let mut t = NvmlProcTracker::default();
        let mono0 = 1_000 * SEC;
        t.ingest(&[s(1, T0, 10, 0)], T0, mono0, |_| true);
        // saat 60 sn ileri, monoton yalnız 1 sn ilerledi: satır taze kalmalı
        t.ingest(&[], T0 + 61 * SEC, mono0 + SEC, |_| true);
        assert!(!is_stale(
            mono0 + SEC - row(&t, 1).unwrap().measured_mono_us
        ));
    }

    #[test]
    fn forget_drops_reused_pid() {
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(7, T0, 12, 0)], T0, true);
        t.forget(7);
        assert!(row(&t, 7).is_none());
    }

    #[test]
    fn reused_pid_rejects_old_sample_on_later_polls() {
        // Codex bulgusu: eski sürecin örneği (imleç−1 ile) sonraki turlarda tekrar gelip
        // yeni sürece yazılıyordu.
        let mut t = NvmlProcTracker::default();
        ingest(&mut t, &[s(7, T0, 12, 0)], T0, true);
        t.forget(7);
        // aynı tur, araya PID'siz boş bir tur (Codex bulgusu) ve sonraki turlarda eski
        // örnek tekrar geliyor
        ingest(&mut t, &[s(7, T0, 12, 0)], T0, true);
        ingest(&mut t, &[], T0 + SEC / 2, true);
        assert!(t.pids().contains(&7), "reddetme sınırındaki PID izlenmeli");
        for k in 2..4 {
            ingest(&mut t, &[s(7, T0, 12, 0)], T0 + k * SEC / 2, true);
            assert!(
                row(&t, 7).is_none(),
                "eski süreç örneği yeni sürece yazıldı"
            );
        }
        // yeni süreçten gerçek örnek gelince gösterilir ve sınır kalkar
        ingest(&mut t, &[s(7, T0 + 2 * SEC, 3, 0)], T0 + 2 * SEC, true);
        assert_eq!(row(&t, 7).map(|r| r.dec), Some(3));
    }

    #[test]
    fn redelivered_sample_after_clock_step_back_does_not_get_younger() {
        // Codex bulgusu: saat geri alındıktan sonra aynı eski örnek (imleç−1) tekrar
        // gelince gecikme 0 sayılıp örnek gençleşiyordu.
        let mut t = NvmlProcTracker::default();
        let mono0 = 1_000 * SEC;
        t.ingest(&[s(1, T0, 10, 0)], T0, mono0, |_| true);
        t.ingest(&[s(1, T0, 10, 0)], T0 - 30 * SEC, mono0 + 3 * SEC, |_| true);
        assert!(is_stale(
            mono0 + 3 * SEC - row(&t, 1).unwrap().measured_mono_us
        ));
    }

    /// Gerçek NVML kaydı (testdata/nvml_trace.txt, imleçli sorgu) yeniden oynatılır:
    /// - gösterilen değer o ana kadar görülen en yeni ölçümdür,
    /// - satır yaşı NVML zaman damgasıyla tutarlıdır (bayat/taze ayrımı buna dayanır),
    /// - 10 sn'den eski ölçüm gösterilmez, DROP_AFTER içindeki ölçüm kaybolmaz.
    #[test]
    fn replay_recorded_nvml_trace() {
        let trace = include_str!("testdata/nvml_trace.txt");
        let mut polls: Vec<(u64, Vec<ProcSample>)> = Vec::new();
        for line in trace
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            let f: Vec<u64> = line
                .split_whitespace()
                .skip(1)
                .map(|v| v.parse().unwrap())
                .collect();
            if line.starts_with("poll") {
                polls.push((f[0], Vec::new()));
            } else {
                polls.last_mut().unwrap().1.push(ProcSample {
                    pid: f[0] as u32,
                    ts: f[1],
                    dec: f[2] as u32,
                    enc: f[3] as u32,
                    sm: f[4] as u32,
                });
            }
        }
        assert!(polls.len() > 20, "kayıt çok kısa");

        let mut t = NvmlProcTracker::default();
        let mut newest: HashMap<u32, ProcSample> = HashMap::new();
        let mut fresh_rows = 0;
        for (wall, buf) in &polls {
            t.ingest(buf, *wall, *wall, |_| true);
            for x in buf {
                if newest.get(&x.pid).is_none_or(|e| x.ts >= e.ts) {
                    newest.insert(x.pid, *x);
                }
            }
            let shown: HashSet<u32> = t.rows().iter().map(|r| r.pid).collect();
            for r in t.rows() {
                let e = newest[&r.pid];
                assert_eq!(
                    (r.dec, r.enc, r.sm),
                    (e.dec, e.enc, e.sm),
                    "en yeni ölçüm değil"
                );
                let age = wall.saturating_sub(e.ts);
                assert_eq!(
                    wall - r.measured_mono_us,
                    age,
                    "yaş NVML damgasıyla tutarsız"
                );
                assert!(age <= us(DROP_AFTER), "10 sn'den eski satır gösterildi");
                if !is_stale(age) {
                    fresh_rows += 1;
                }
            }
            for (pid, e) in &newest {
                if wall.saturating_sub(e.ts) <= us(DROP_AFTER) {
                    assert!(shown.contains(pid), "ölçüm kayboldu: pid {pid}");
                }
            }
        }
        assert!(fresh_rows > 0, "kayıtta hiç taze satır yok");
    }
}
