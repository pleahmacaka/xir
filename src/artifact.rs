//! exb (execution binary): the single build artifact.
//! Text header with target metadata, a blank line, then optimized LLVM bitcode
//! carrying debug info.
//!
//! ```text
//! XIRB 1
//! triple=x86_64-unknown-linux-gnu
//! cpu=znver4
//! features=
//! fs=/var/data          (zero or more, one per allowed path)
//! source=hello.xr
//! bitcode=1234
//!
//! <bitcode bytes>
//! ```

use crate::target::Target;

const MAGIC: &str = "XIRB 1";

#[derive(Clone, Debug)]
pub struct Artifact {
    pub target: Target,
    pub fs_allow: Vec<String>,
    pub source: String,
    pub bitcode: Vec<u8>,
}

impl Artifact {
    pub fn encode(&self) -> Vec<u8> {
        let mut h = format!(
            "{MAGIC}\ntriple={}\ncpu={}\nfeatures={}\n",
            self.target.triple, self.target.cpu, self.target.features
        );
        for p in &self.fs_allow {
            h.push_str(&format!("fs={p}\n"));
        }
        h.push_str(&format!("source={}\nbitcode={}\n\n", self.source, self.bitcode.len()));
        let mut out = h.into_bytes();
        out.extend_from_slice(&self.bitcode);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Artifact, String> {
        let sep = bytes.windows(2).position(|w| w == b"\n\n").ok_or("missing header terminator")?;
        let header = std::str::from_utf8(&bytes[..sep]).map_err(|_| "header is not UTF-8")?;
        let body = &bytes[sep + 2..];
        let mut lines = header.lines();
        if lines.next() != Some(MAGIC) {
            return Err(format!("not an exb artifact (expected `{MAGIC}`)"));
        }
        let (mut triple, mut cpu, mut features, mut source, mut len) = (None, None, None, None, None);
        let mut fs_allow = Vec::new();
        for l in lines {
            let (k, v) = l.split_once('=').ok_or_else(|| format!("bad header line `{l}`"))?;
            match k {
                "triple" => triple = Some(v.to_string()),
                "cpu" => cpu = Some(v.to_string()),
                "features" => features = Some(v.to_string()),
                "fs" => fs_allow.push(v.to_string()),
                "source" => source = Some(v.to_string()),
                "bitcode" => len = Some(v.parse::<usize>().map_err(|_| "bad bitcode length")?),
                _ => return Err(format!("unknown header key `{k}`")),
            }
        }
        let len = len.ok_or("missing bitcode length")?;
        if len != body.len() {
            return Err(format!("bitcode length {} does not match header {len}", body.len()));
        }
        Ok(Artifact {
            target: Target {
                triple: triple.ok_or("missing triple")?,
                cpu: cpu.ok_or("missing cpu")?,
                features: features.ok_or("missing features")?,
            },
            fs_allow,
            source: source.ok_or("missing source")?,
            bitcode: body.to_vec(),
        })
    }
}
