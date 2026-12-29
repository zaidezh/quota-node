//! Display slots are independent of source indices in the IPC history.
use serde::{Deserialize, Serialize};

pub const VISIBLE: usize = 3;
pub const CARD_WIDTH: f32 = 224.;
pub const GAP: f32 = 4.;
pub const AXIS: f32 = 20.;
pub const DOCK: f32 = AXIS + crate::knurled_fader::HEIGHT;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LaneId(pub String);

// Only this adapter knows the order of existing IPC fields. Registry order
// and persisted display order are both independent of the wire format.
const IPC_IDS: [&str; 3] = ["codex", "gemini", "claude"];
pub fn sources() -> Vec<LaneId> {
    IPC_IDS.map(|name| LaneId(name.into())).into()
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaneWindow {
    pub order: Vec<LaneId>,
    pub offset: usize,
}
impl Default for LaneWindow {
    fn default() -> Self {
        Self::new(&sources(), &[], 0)
    }
}
impl LaneWindow {
    pub fn new(catalog: &[LaneId], saved: &[LaneId], offset: usize) -> Self {
        let mut order = Vec::with_capacity(catalog.len());
        for id in saved.iter().chain(catalog) {
            if catalog.contains(id) && !order.contains(id) {
                order.push(id.clone());
            }
        }
        let offset = offset.min(order.len().saturating_sub(VISIBLE));
        Self { order, offset }
    }
    pub fn visible(&self) -> &[LaneId] {
        &self.order[self.offset..(self.offset + VISIBLE).min(self.order.len())]
    }
    pub fn slots(
        &self,
    ) -> impl DoubleEndedIterator<Item = (usize, &LaneId, Option<usize>)> + Clone {
        self.visible()
            .iter()
            .enumerate()
            .map(|(slot, id)| (slot, id, IPC_IDS.iter().position(|key| *key == id.0)))
    }
    pub fn bound(&self) -> impl DoubleEndedIterator<Item = usize> + Clone + '_ {
        self.slots().filter_map(|(_, _, index)| index)
    }
    pub fn shift(&self, delta: isize) -> usize {
        self.offset
            .saturating_add_signed(delta)
            .min(self.order.len().saturating_sub(VISIBLE))
    }
    pub fn moved(&self, slot: usize, delta: isize) -> Option<(Vec<LaneId>, usize)> {
        let from = self.offset + slot;
        let to = from.checked_add_signed(delta)?;
        if slot >= self.visible().len() || to >= self.order.len() {
            return None;
        }
        let mut order = self.order.clone();
        order.swap(from, to);
        let offset = self.offset.clamp((to + 1).saturating_sub(VISIBLE), to);
        Some((order, offset))
    }
}

pub fn row_height(height: f32, count: usize) -> f32 {
    ((height - GAP * count.saturating_sub(1) as f32) / count.max(1) as f32).max(0.)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sliding_window_and_cross_page_swap() {
        for n in 3..=6 {
            let catalog: Vec<_> = (0..n).map(|i| LaneId(format!("pool-{i}"))).collect();
            let first = LaneWindow::new(&catalog, &[], 0);
            assert_eq!(first.visible(), &catalog[0..3]);
            assert_eq!(first.shift(-1), 0);
            assert_eq!(LaneWindow::new(&catalog, &[], 99).offset, n - 3);
            if n > 3 {
                let second = LaneWindow::new(&catalog, &[], first.shift(1));
                assert_eq!(second.visible(), &catalog[1..4]);
                assert_eq!(second.shift(-1), 0);
                let (order, offset) = first.moved(2, 1).unwrap();
                assert_eq!(
                    LaneWindow::new(&catalog, &order, offset).visible(),
                    &[catalog[1].clone(), catalog[3].clone(), catalog[2].clone()]
                );
            }
        }
    }
    #[test]
    fn restore_skips_unknown_duplicates_and_appends_new_sources() {
        let c = sources();
        let saved = [c[2].clone(), c[2].clone(), LaneId("gone".into())];
        let w = LaneWindow::new(&c, &saved, 0);
        assert_eq!(w.bound().collect::<Vec<_>>(), [2, 0, 1]);
        assert!(w.moved(0, -1).is_none());
    }
}
