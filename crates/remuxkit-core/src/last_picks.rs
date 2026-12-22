use serde::{Deserialize, Serialize};

use crate::spec::{VideoCodec, VideoEncoder};
use crate::store::Document;
use crate::tools::{DecodeOn, Devices};

/// What the user picked last, as the store keeps it for the next start.
/// `None` is a pick the user never made
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastPicks {
    pub decode_on: Option<DecodeOn>,
    /// What a track's encode starts on when it is switched on
    pub encode_on: Option<EncodeOn>,
    /// Whether an encode starts in expert mode
    pub expert: Option<bool>,
    /// The saved set a line of its encoder starts as in expert mode
    pub saved_set: Option<PickedSet>,
}

/// An encoder, and the full name of the GPU it runs on
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodeOn {
    pub encoder: VideoEncoder,
    /// `None` for the CPU, for VideoToolbox, which picks its own GPU, and
    /// for an encoder on its default GPU
    pub gpu: Option<String>,
}

/// A saved set by its encoder and its name. The store holds its parameters
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickedSet {
    pub codec: VideoCodec,
    pub encoder: VideoEncoder,
    pub name: String,
}

impl Document for LastPicks {
    const NAME: &'static str = "last-picks";
    const VERSION: u32 = 1;
}

impl LastPicks {
    /// Puts each pick `newer` holds in the place of the one here. A pick
    /// `newer` leaves out stays
    pub fn update(&mut self, newer: LastPicks) {
        self.decode_on = newer.decode_on.or(self.decode_on.take());
        self.encode_on = newer.encode_on.or(self.encode_on.take());
        self.expert = newer.expert.or(self.expert);
        self.saved_set = newer.saved_set.or(self.saved_set.take());
    }

    /// The picks with each GPU that `devices` does not hold replaced by
    /// the default, since a job fails on such a GPU. A GPU that decodes by
    /// default is `DecodeOn::Default` too, as a picker offers it
    pub fn found_on(mut self, devices: &Devices) -> LastPicks {
        if let Some(DecodeOn::Gpu(name)) = &self.decode_on {
            let gpu = devices.decode_gpus.iter().find(|gpu| gpu.name == *name);
            if gpu.is_none_or(|gpu| gpu.decodes_by_default) {
                self.decode_on = Some(DecodeOn::Default);
            }
        }
        if let Some(EncodeOn { encoder, gpu }) = &mut self.encode_on {
            let found = (devices.encode.iter())
                .any(|device| device.encoder == *encoder && device.gpu == *gpu);
            if !found {
                *gpu = None;
            }
        }

        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use crate::tools::{DecodeGpu, EncodeDevice};

    fn decode_on(gpu: &str) -> Option<DecodeOn> {
        Some(DecodeOn::Gpu(gpu.to_owned()))
    }

    fn nvenc(gpu: Option<&str>) -> Option<EncodeOn> {
        Some(EncodeOn {
            encoder: VideoEncoder::Nvenc,
            gpu: gpu.map(str::to_owned),
        })
    }

    /// Both GPUs decode, GPU A by default. NVENC runs on GPU B alone
    fn two_gpus() -> Devices {
        let decodes = |name: &str, decodes_by_default| DecodeGpu {
            name: name.to_owned(),
            decodes_by_default,
            codecs: vec![VideoCodec::Hevc],
            refused_codecs: Vec::new(),
        };

        Devices {
            decode_gpus: vec![decodes("GPU A", true), decodes("GPU B", false)],
            encode: vec![EncodeDevice {
                gpu: Some("GPU B".to_owned()),
                encoder: VideoEncoder::Nvenc,
                codecs: Vec::new(),
                refused_codecs: Vec::new(),
                encodes_by_default: true,
            }],
            ..Devices::default()
        }
    }

    #[test]
    fn a_gpu_that_is_gone_gives_way_to_the_default() {
        let on = |gpu| LastPicks {
            decode_on: decode_on(gpu),
            encode_on: nvenc(Some(gpu)),
            ..LastPicks::default()
        };
        let defaults = LastPicks {
            decode_on: Some(DecodeOn::Default),
            encode_on: nvenc(None),
            ..LastPicks::default()
        };

        assert_eq!(on("GPU B").found_on(&two_gpus()), on("GPU B"));
        assert_eq!(on("GPU C").found_on(&two_gpus()), defaults);
        assert_eq!(on("GPU B").found_on(&Devices::default()), defaults);
        // GPU A is there. It decodes by default, and NVENC does not run on it
        assert_eq!(on("GPU A").found_on(&two_gpus()), defaults);

        let cpu = LastPicks {
            decode_on: Some(DecodeOn::Cpu),
            ..LastPicks::default()
        };
        assert_eq!(cpu.clone().found_on(&Devices::default()), cpu);
    }

    #[test]
    fn a_save_of_one_pick_keeps_the_others_in_the_file() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::at(folder.path().to_owned());
        let save = |picked: LastPicks| {
            let saved = store.update::<LastPicks>(|held| held.update(picked));
            saved.unwrap();
        };

        let all = LastPicks {
            decode_on: decode_on("GPU B"),
            encode_on: nvenc(Some("GPU B")),
            expert: Some(true),
            saved_set: Some(PickedSet {
                codec: VideoCodec::Hevc,
                encoder: VideoEncoder::Cpu,
                name: "grain".to_owned(),
            }),
        };

        save(LastPicks {
            decode_on: all.decode_on.clone(),
            expert: all.expert,
            ..LastPicks::default()
        });
        save(LastPicks {
            encode_on: all.encode_on.clone(),
            saved_set: all.saved_set.clone(),
            ..LastPicks::default()
        });

        assert_eq!(store.read::<LastPicks>().unwrap(), all);
    }
}
