use super::*;

pub trait ActivationProvider {
    fn activate(&self, attempt_id: i64) -> Result<()>;
    fn observe(&self, attempt_id: i64) -> Result<ActivationEvidence>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationEvidence {
    Present,
    Absent,
}

// An inert durable receipt in a separate fixture directory models a response lost
// after an external effect. It is never a process, terminal, or wake operation.
pub struct FakeProvider {
    markers: PathBuf,
}

impl FakeProvider {
    pub fn new(root: &Path) -> Result<Self> {
        let markers = root.join("fake-activations");
        fs::create_dir_all(&markers)?;
        File::open(root)?.sync_all()?;
        Ok(Self { markers })
    }

    pub fn enrolled(root: &Path, engine: &Engine) -> Result<Self> {
        let conn = engine.connect()?;
        let recovery: Option<String> = conn.query_row(
            "SELECT recovery_id FROM history WHERE mode<>'historical'",
            [],
            |r| r.get(0),
        )?;
        if recovery.is_some() {
            let namespace = root.join(engine.history_id()?.generation);
            fs::create_dir_all(&namespace)?;
            File::open(root)?.sync_all()?;
            return Self::new(&namespace);
        }
        Self::new(root)
    }

    fn path(&self, id: i64) -> PathBuf {
        self.markers.join(id.to_string())
    }
}

impl ActivationProvider for FakeProvider {
    fn activate(&self, id: i64) -> Result<()> {
        fs::create_dir(self.path(id)).context("create fake activation receipt exactly once")?;
        File::open(&self.markers)?.sync_all()?;
        Ok(())
    }

    fn observe(&self, id: i64) -> Result<ActivationEvidence> {
        let markers =
            File::open(&self.markers).context("open fake activation receipt directory")?;
        match fs::symlink_metadata(self.path(id)) {
            Ok(info) if info.file_type().is_dir() => {
                markers.sync_all()?;
                Ok(ActivationEvidence::Present)
            }
            Ok(_) => bail!("invalid fake activation receipt"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ActivationEvidence::Absent),
            Err(error) => Err(error.into()),
        }
    }
}

pub(super) fn reconcile_evidence(
    provider: &FakeProvider,
    attempt_id: i64,
) -> Result<ActivationEvidence> {
    provider.observe(attempt_id).map_err(|_| {
        Rejected(
            "OBSERVATION_UNAVAILABLE",
            "could not verify the fake activation receipt; reservation remains held",
        )
        .into()
    })
}
