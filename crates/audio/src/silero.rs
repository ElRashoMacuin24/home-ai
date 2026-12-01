use std::path::Path;

use ort::{
    session::{HasSelectedOutputs, OutputSelector, RunOptions, Session},
    value::Tensor,
};

// Link the ONNX Runtime shipped with the same Sherpa package used for STT and TTS.
extern crate sherpa_onnx as _;

use crate::AudioError;

pub(crate) const VAD_WINDOW_SAMPLES: usize = 512;
const STATE_SHAPE: [usize; 3] = [2, 1, 64];
const STATE_SIZE: usize = 128;

/// The 16 kHz Silero v4 export from k2-fsa exposes probability and recurrent
/// memory separately. Keeping the window and state tensors alive avoids
/// copying a growing speech segment on every inference.
pub(crate) struct Silero {
    session: Session,
    audio: Tensor<f32>,
    hidden: Tensor<f32>,
    cell: Tensor<f32>,
    outputs: RunOptions<HasSelectedOutputs>,
}

impl Silero {
    pub(crate) fn open(path: &Path) -> Result<Self, AudioError> {
        if !path.is_file() {
            return Err(AudioError::VadModel(path.to_owned()));
        }
        Ok(Self::load(path)?)
    }

    fn load(path: &Path) -> ort::Result<Self> {
        let session = Session::builder(home_turn::ort_environment()?)?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .commit_from_file(path)?;
        if !session
            .inputs()
            .iter()
            .map(|item| item.name())
            .eq(["x", "h", "c"])
            || !session
                .outputs()
                .iter()
                .map(|item| item.name())
                .eq(["prob", "new_h", "new_c"])
        {
            return Err(ort::Error::new(
                "expected the 16 kHz k2-fsa Silero v4 ONNX export",
            ));
        }
        let audio = Tensor::from_array(([1, VAD_WINDOW_SAMPLES], vec![0.0; VAD_WINDOW_SAMPLES]))?;
        let hidden = Tensor::from_array((STATE_SHAPE, vec![0.0; STATE_SIZE]))?;
        let cell = Tensor::from_array((STATE_SHAPE, vec![0.0; STATE_SIZE]))?;
        let outputs = RunOptions::new()?.with_outputs(
            OutputSelector::default()
                .preallocate("prob", Tensor::from_array(([1usize, 1], vec![0.0_f32]))?)
                .preallocate(
                    "new_h",
                    Tensor::from_array((STATE_SHAPE, vec![0.0_f32; STATE_SIZE]))?,
                )
                .preallocate(
                    "new_c",
                    Tensor::from_array((STATE_SHAPE, vec![0.0_f32; STATE_SIZE]))?,
                ),
        );
        let mut model = Self {
            session,
            audio,
            hidden,
            cell,
            outputs,
        };
        // Check the model's tensor geometry and pay the first inference cost at startup.
        model.probability(&[0.0; VAD_WINDOW_SAMPLES])?;
        model.hidden.extract_tensor_mut().1.fill(0.0);
        model.cell.extract_tensor_mut().1.fill(0.0);
        Ok(model)
    }

    pub(crate) fn probability(&mut self, samples: &[f32; VAD_WINDOW_SAMPLES]) -> ort::Result<f32> {
        self.audio.extract_tensor_mut().1.copy_from_slice(samples);
        let outputs = self.session.run_with_options(
            ort::inputs![&self.audio, &self.hidden, &self.cell],
            &self.outputs,
        )?;
        self.hidden
            .extract_tensor_mut()
            .1
            .copy_from_slice(outputs["new_h"].try_extract_tensor::<f32>()?.1);
        self.cell
            .extract_tensor_mut()
            .1
            .copy_from_slice(outputs["new_c"].try_extract_tensor::<f32>()?.1);
        Ok(outputs["prob"].try_extract_tensor::<f32>()?.1[0])
    }
}
