#[cfg(feature = "display")]
pub use home_face::DisplayHandle;

// A shared optional-display interface keeps the headless audio path free of
// graphics dependencies. The audio-only build cannot construct a handle.
#[cfg(not(feature = "display"))]
pub enum DisplayHandle {}

#[cfg(not(feature = "display"))]
impl DisplayHandle {
    pub fn set_state(&self, _: home_proto::FaceState) {
        match *self {}
    }

    pub fn set_state_at(&self, _: home_proto::FaceState, _: std::time::Instant) {
        match *self {}
    }

    pub fn set_amplitude(&self, _: f32) {
        match *self {}
    }

    pub fn mark_speech(&self, _: std::time::Instant) {
        match *self {}
    }

    pub fn mark_wake(&self, _: std::time::Instant) {
        match *self {}
    }

    pub fn mark_handoff(&self, _: bool, _: std::time::Instant) {
        match *self {}
    }
}
