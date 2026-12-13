//! exb (execution binary): the single build artifact.
//! Text header with target metadata, a blank line, then optimized LLVM bitcode
//! (with debug info): the main module first, then each `use`d module.
//!
//! ```text
//! XIRB 3
//! triple=x86_64-unknown-linux-gnu
//! cpu=znver4
//! features=
//! fs=/var/data                      (zero or more, one per allowed path)
//! source=app.xr
//! slot=worker.step                  (cross-module call slots, in slot order)
//! module=worker<TAB>/abs/worker.xr<TAB><bitcode len><TAB><source blake3><TAB><interface signature>
//! bitcode=1234                      (main module)
//!
//! <main bitcode><module bitcode>...
//! ```

use crate::target::Target;

const MAGIC: &str = "XIRB 3";

#[derive(Clone, Debug)]
pub struct ModBlob {
    pub name: String,
    /// Absolute source path: replacement recompiles from here.
    pub path: String,
    /// blake3 of the source the bitcode was compiled from: replacement compares
    /// against it, so an edit made while the build ran is still picked up.
    pub hash: String,
    pub iface: String,
    pub bitcode: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Artifact {
    pub target: Target,
    pub fs_allow: Vec<String>,
    pub source: String,
    pub slots: Vec<(String, String)>,
    pub bitcode: Vec<u8>,
    pub mods: Vec<ModBlob>,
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
        h.push_str(&format!("source={}\n", self.source));
        for (m, f) in &self.slots {
            h.push_str(&format!("slot={m}.{f}\n"));
        }
        for m in &self.mods {
            h.push_str(&format!(
                "module={}\t{}\t{}\t{}\t{}\n",
                m.name,
                m.path,
                m.bitcode.len(),
                m.hash,
                m.iface
            ));
        }
        h.push_str(&format!("bitcode={}\n\n", self.bitcode.len()));
        let mut out = h.into_bytes();
        out.extend_from_slice(&self.bitcode);
        for m in &self.mods {
            out.extend_from_slice(&m.bitcode);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Artifact, String> {
        let sep = bytes
            .windows(2)
            .position(|w| w == b"\n\n")
            .ok_or("missing header terminator")?;
        let header = std::str::from_utf8(&bytes[..sep]).map_err(|_| "header is not UTF-8")?;
        let mut body = &bytes[sep + 2..];
        let mut lines = header.lines();
        if lines.next() != Some(MAGIC) {
            return Err(format!("not an exb artifact (expected `{MAGIC}`)"));
        }
        let (mut triple, mut cpu, mut features, mut source, mut len) =
            (None, None, None, None, None);
        let mut fs_allow = Vec::new();
        let mut slots = Vec::new();
        let mut mods = Vec::new();
        for l in lines {
            let (k, v) = l
                .split_once('=')
                .ok_or_else(|| format!("bad header line `{l}`"))?;
            match k {
                "triple" => triple = Some(v.to_string()),
                "cpu" => cpu = Some(v.to_string()),
                "features" => features = Some(v.to_string()),
                "fs" => fs_allow.push(v.to_string()),
                "source" => source = Some(v.to_string()),
                "slot" => {
                    let (m, f) = v.split_once('.').ok_or_else(|| format!("bad slot `{v}`"))?;
                    slots.push((m.to_string(), f.to_string()));
                }
                "module" => {
                    let p: Vec<&str> = v.splitn(5, '\t').collect();
                    if p.len() != 5 {
                        return Err(format!("bad module line `{v}`"));
                    }
                    let n = p[2]
                        .parse::<usize>()
                        .map_err(|_| "bad module bitcode length")?;
                    mods.push((
                        p[0].to_string(),
                        p[1].to_string(),
                        n,
                        p[3].to_string(),
                        p[4].to_string(),
                    ));
                }
                "bitcode" => len = Some(v.parse::<usize>().map_err(|_| "bad bitcode length")?),
                _ => return Err(format!("unknown header key `{k}`")),
            }
        }
        let len = len.ok_or("missing bitcode length")?;
        let total = len + mods.iter().map(|m| m.2).sum::<usize>();
        if total != body.len() {
            return Err(format!(
                "bitcode length {} does not match header {total}",
                body.len()
            ));
        }
        let main = body[..len].to_vec();
        body = &body[len..];
        let mut blobs = Vec::new();
        for (name, path, n, hash, iface) in mods {
            blobs.push(ModBlob {
                name,
                path,
                hash,
                iface,
                bitcode: body[..n].to_vec(),
            });
            body = &body[n..];
        }
        for (m, _) in &slots {
            if !blobs.iter().any(|b| &b.name == m) {
                return Err(format!("slot refers to unknown module `{m}`"));
            }
        }
        Ok(Artifact {
            target: Target {
                triple: triple.ok_or("missing triple")?,
                cpu: cpu.ok_or("missing cpu")?,
                features: features.ok_or("missing features")?,
            },
            fs_allow,
            source: source.ok_or("missing source")?,
            slots,
            bitcode: main,
            mods: blobs,
        })
    }
}
