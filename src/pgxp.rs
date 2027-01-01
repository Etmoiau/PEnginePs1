// Cache local ao thread de emulação. Uma projeção pode chegar à GPU no
// quadro seguinte, mas não deve ser reutilizada indefinidamente.
use std::cell::RefCell;

#[derive(Clone, Copy, Default)]
struct Projection {
    key: (i16, i16),
    x: f32,
    y: f32,
    inv_z: f32,
    frame: u64,
}

const SETS: usize = 4096;

struct Cache {
    frame: u64,
    sets: Vec<[Projection; 4]>,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache {
        frame: 2,
        sets: vec![[Projection::default(); 4]; SETS],
    });
}

fn index(x: i16, y: i16) -> usize {
    let key = (x as u16 as u32) | ((y as u16 as u32) << 16);
    (key.wrapping_mul(0x9e3779b9) >> (32 - SETS.ilog2())) as usize
}

pub fn begin_frame() {
    CACHE.with_borrow_mut(|c| c.frame += 1);
}

pub fn clear_pgxp_cache() {
    CACHE.with_borrow_mut(|c| c.frame += 2);
}

pub fn record_pgxp(sx: i16, sy: i16, x: f32, y: f32, inv_z: f32) {
    CACHE.with_borrow_mut(|c| {
        let set = &mut c.sets[index(sx, sy)];
        let key = (sx, sy);
        let slot = set.iter().position(|v| v.key == key)
            .unwrap_or_else(|| (0..4).min_by_key(|&i| set[i].frame).unwrap());
        set[slot] = Projection { key, x, y, inv_z, frame: c.frame };
    });
}

pub fn lookup_pgxp(sx: i16, sy: i16, off_x: i32, off_y: i32) -> (f32, f32, f32) {
    CACHE.with_borrow(|c| {
        for v in &c.sets[index(sx, sy)] {
            if v.key == (sx, sy) && c.frame - v.frame <= 1 {
                return (v.x + off_x as f32, v.y + off_y as f32, v.inv_z);
            }
        }
        ((sx as i32 + off_x) as f32, (sy as i32 + off_y) as f32, 0.0)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_projection_expires() {
        record_pgxp(10, 5, 10.2, 5.1, 0.1);
        record_pgxp(10, 5, 10.5, 5.5, 0.2);
        begin_frame();
        assert_eq!(lookup_pgxp(10, 5, 0, 240), (10.5, 245.5, 0.2));
        begin_frame();
        assert_eq!(lookup_pgxp(10, 5, 0, 0).2, 0.0);
        record_pgxp(10, 5, 10.5, 5.5, 0.2);
        clear_pgxp_cache();
        assert_eq!(lookup_pgxp(10, 5, 0, 0).2, 0.0);
    }
}
