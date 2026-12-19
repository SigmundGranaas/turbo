//! What the demos share: the clouds' diagnostic picture drawn through Run and read back.

use image::RgbaImage;
use turbomap_clouds::{CloudParams, CloudScene};
use turbomap_golden::gpu;
use vermeer_passes::run::{Frame, Pool, Programs};

/// The clouds' programs made for the headless target, and the memory its frames draw with.
pub struct Painter {
    programs: Programs,
    pool: Pool,
}

impl Painter {
    pub fn new(gpu: &gpu::Gpu) -> Self {
        let draws = CloudScene::programs(gpu::TARGET_FORMAT, 1).unwrap_or_else(|e| panic!("the clouds' programs: {e}"));
        let programs = Programs::with_draws(&gpu.timeline, Vec::new(), draws).unwrap_or_else(|e| panic!("{e}"));
        let pool = Pool::new(&programs);
        Self { programs, pool }
    }

    /// `scene`'s diagnostic picture (the backdrop, the clouds over it) at `width` x `height`, as `params` say.
    pub fn picture(&mut self, scene: &CloudScene, width: u32, height: u32, params: &CloudParams) -> RgbaImage {
        let mut frame = Frame::new(&self.programs);
        let target = frame.texture(width, height, gpu::TARGET_FORMAT);
        let picture = scene.picture(&mut frame, 0, target, params).unwrap_or_else(|e| panic!("{e}"));
        let back = frame.readback(picture).unwrap_or_else(|e| panic!("{e}"));
        let ran = frame.run(&mut self.pool, &[back]).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(ran.ticket().wait(), vermeer_gpu::Outcome::Done), "the cloud picture did not finish");
        let bytes = ran.bytes(back).unwrap_or_else(|e| panic!("{e}")).expect("the picture was read back");
        RgbaImage::from_raw(width, height, bytes).expect("a picture's bytes are its pixels")
    }
}
