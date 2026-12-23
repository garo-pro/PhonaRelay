//! Speed measurement with a fixed text.
//!
//! The text is ordinary prose with sentences of different lengths. It is spoken
//! with the voice the server names, the same one for every device, so the scores
//! of all devices can be compared.

use std::time::Instant;

use anyhow::bail;
use phonarelay_protocol::messages::BenchmarkResult;
use phonarelay_protocol::speech::{SpeechOptions, SpeechTask, duration_ms};
use phonarelay_protocol::voices::VoiceSpec;
use tokio_util::sync::CancellationToken;

use crate::voices::VoiceStore;
use crate::worker::{Compute, WorkerHandle};

const WARMUP: &str = "This first sentence warms up the device. It is not measured.";

const TEXT: &str = "The harbour was quiet when the first boats came in. \
Nobody had expected them before noon, because the wind had turned during the night and the sea beyond the lighthouse was still rough. \
A few people stood at the wall and counted the sails. \
Seven had left on Monday; six were coming back. \
Then someone shouted, and all of them saw the last one, far out and very small, moving slowly along the edge of the light. \
It took another hour. \
When the ropes were tied at last, the oldest of the fishermen climbed up the ladder, looked around, and asked whether there was any coffee left. \
There was. \
They sat down in the long room above the store, opened the windows, and told the whole story twice, once for those who had been there and once for those who had not. \
What would you have done in their place?";

/// Measures the speed of a running worker. The warm-up is not counted: it loads
/// the voice and includes one-time GPU setup costs.
pub async fn measure(
    worker: &mut WorkerHandle,
    store: &VoiceStore,
    voice: &VoiceSpec,
) -> anyhow::Result<BenchmarkResult> {
    let (model, config) = (store.model_path(voice), store.config_path(voice));
    let cancel = CancellationToken::new();
    let task = |text: &str| SpeechTask {
        text: text.to_string(),
        options: SpeechOptions::default(),
        stream: false,
        coded_audio: false,
    };
    // GPUs also prepare for the lengths of the sentences, so the text itself runs once uncounted.
    worker.speak(&model, &config, &task(WARMUP), &cancel, |_, _| {}).await?;
    worker.speak(&model, &config, &task(TEXT), &cancel, |_, _| {}).await?;

    let mut audio_ms = 0;
    let started = Instant::now();
    let processing_ms = worker
        .speak(&model, &config, &task(TEXT), &cancel, |rate, pcm| {
            audio_ms += duration_ms(pcm.len() as u64, rate);
        })
        .await?;
    let wall_ms = started.elapsed().as_millis() as u64;
    if audio_ms == 0 {
        bail!("the voice produced no audio");
    }
    Ok(BenchmarkResult {
        voice: voice.name.clone(),
        backend: worker.compute.backend,
        audio_ms,
        processing_ms: processing_ms.max(1).min(wall_ms.max(1)),
    })
}

/// Starts a worker, measures and stops it again.
pub async fn run(compute: Compute, store: &VoiceStore, voice: &VoiceSpec) -> anyhow::Result<BenchmarkResult> {
    let mut worker = WorkerHandle::start(compute).await?;
    let result = measure(&mut worker, store, voice).await;
    worker.shutdown().await;
    result
}
