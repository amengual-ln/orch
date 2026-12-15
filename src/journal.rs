//! Versioned, private JSONL journals for the sessions owned by one TUI.
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    events::AgentEvent,
    session::{Provider, Snapshot, Status},
};

const VERSION: u32 = 1;
// A JSON string may occupy six bytes per byte of the original string.
const MAX_LINE: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Metadata {
    pub alias: String,
    #[serde(with = "unix_path")]
    pub cwd: PathBuf,
    pub provider: Provider,
}

mod unix_path {
    use super::*;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Text(String),
        Bytes(Vec<u8>),
    }

    pub fn serialize<S: serde::Serializer>(path: &Path, serializer: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(path) => serializer.serialize_str(path),
            None => serializer.serialize_bytes(path.as_os_str().as_bytes()),
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PathBuf, D::Error> {
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Text(path) => PathBuf::from(path),
            Repr::Bytes(bytes) => PathBuf::from(std::ffi::OsString::from_vec(bytes)),
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "record", rename_all = "snake_case")]
pub(crate) enum Record {
    Session { version: u32, metadata: Metadata },
    Turn { id: u64, prompt: String },
    Event { id: u64, event: AgentEvent },
}

pub(crate) struct Store {
    lock: Arc<File>,
    path: PathBuf,
    pub next_id: u64,
}

pub(crate) struct Restored {
    pub id: u64,
    pub metadata: Metadata,
    pub snapshot: Snapshot,
    pub journal: Journal,
}

#[derive(Clone)]
pub(crate) struct Journal {
    file: Arc<File>,
    lock: Arc<File>,
    path: PathBuf,
}

impl Store {
    pub fn agy_profile(&self, id: u64) -> PathBuf {
        self.path.join(format!("session-{id}.agy"))
    }

    pub fn open(path: PathBuf) -> Result<(Self, Vec<Restored>)> {
        match DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("no se pudo abrir .orch/sessions"),
        }
        let info = fs::symlink_metadata(&path)?;
        ensure!(
            info.is_dir() && info.permissions().mode() & 0o077 == 0,
            ".orch/sessions debe ser un directorio privado"
        );
        let lock = File::open(&path)?;
        lock.try_lock()
            .context("no se pudo bloquear .orch/sessions para uso exclusivo")?;
        let mut store = Self {
            path,
            lock: Arc::new(lock),
            next_id: 1,
        };
        let mut files = Vec::new();
        for entry in fs::read_dir(&store.path)? {
            let entry = entry?;
            let path = entry.path();
            let extension = match path.extension().and_then(|extension| extension.to_str()) {
                Some(extension @ ("jsonl" | "deleting")) => extension,
                _ => continue,
            };
            let id = path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("session-"))
                .and_then(|id| id.parse::<u64>().ok())
                .filter(|id| {
                    *id > 0 && path == store.path.join(format!("session-{id}.{extension}"))
                })
                .with_context(|| format!("nombre de sesión inválido: {}", path.display()))?;
            store.next_id = store
                .next_id
                .max(id.checked_add(1).context("se agotaron los IDs de sesión")?);
            if extension == "deleting" {
                if !path.with_extension("jsonl").try_exists()?
                    && let Err(error) = finish_deletion(&path, &store.lock)
                {
                    tracing::warn!(%error, session_id = id, "session deletion cleanup pending");
                }
                continue;
            }
            ensure!(
                entry.file_type()?.is_file() && entry.metadata()?.permissions().mode() & 0o077 == 0,
                "el journal debe ser un archivo privado: {}",
                path.display()
            );
            files.push((id, path));
        }
        files.sort_unstable_by_key(|(id, _)| *id);
        let mut sessions = Vec::new();
        for (id, path) in files {
            sessions.push(
                store
                    .load(id, &path)
                    .with_context(|| format!("no se pudo restaurar {}", path.display()))?,
            );
        }
        Ok((store, sessions))
    }

    pub fn create(&self, id: u64, metadata: Metadata) -> Result<Journal> {
        let mut temp = tempfile::NamedTempFile::new_in(&self.path)?;
        write_record(
            temp.as_file_mut(),
            &Record::Session {
                version: VERSION,
                metadata,
            },
        )?;
        temp.as_file().sync_data()?;
        let path = self.path.join(format!("session-{id}.jsonl"));
        let file = temp.persist_noclobber(&path)?;
        self.lock.sync_all()?;
        Ok(self.journal(file, path))
    }

    fn journal(&self, file: File, path: PathBuf) -> Journal {
        Journal {
            file: Arc::new(file),
            lock: self.lock.clone(),
            path,
        }
    }

    fn load(&self, id: u64, path: &Path) -> Result<Restored> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let mut reader = BufReader::new(&mut file);
        let mut line = Vec::new();
        ensure!(
            read_line(&mut reader, &mut line)?,
            "cabecera de sesión incompleta"
        );
        let Record::Session { version, metadata } = serde_json::from_slice(&line)? else {
            anyhow::bail!("falta la cabecera de sesión");
        };
        ensure!(
            version == VERSION,
            "versión de sesión no admitida: {version}"
        );
        ensure!(
            metadata.cwd.is_absolute(),
            "el cwd de sesión debe ser absoluto"
        );
        let mut offset = line.len() as u64;
        let mut snapshot = Snapshot::default();
        let mut turn_bytes = 0;
        loop {
            let complete = read_line(&mut reader, &mut line)?;
            if line.is_empty() {
                break;
            }
            if !complete {
                file.set_len(offset)?;
                break;
            }
            offset += line.len() as u64;
            match serde_json::from_slice(&line)? {
                Record::Turn { id, prompt } => {
                    ensure!(
                        snapshot.status != Status::Running
                            && id == snapshot.history.len() as u64 + 1,
                        "inicio de turno fuera de secuencia"
                    );
                    snapshot.check_capacity(&prompt)?;
                    snapshot.start(id, prompt);
                    turn_bytes = 0;
                }
                Record::Event { id, event } => {
                    ensure!(
                        snapshot.status == Status::Running && id == snapshot.history.len() as u64,
                        "evento fuera de su turno"
                    );
                    snapshot.record(&mut turn_bytes, event)?;
                }
                Record::Session { .. } => anyhow::bail!("cabecera de sesión duplicada"),
            }
        }
        file.seek(SeekFrom::Start(offset))?;
        if snapshot.status == Status::Running {
            let id = snapshot.history.len() as u64;
            write_record(
                &mut file,
                &Record::Event {
                    id,
                    event: AgentEvent::TurnInterrupted,
                },
            )?;
            file.sync_data()?;
            snapshot.record(&mut turn_bytes, AgentEvent::TurnInterrupted)?;
        }
        Ok(Restored {
            id,
            metadata,
            snapshot,
            journal: self.journal(file, path.to_owned()),
        })
    }
}

fn finish_deletion(marker: &Path, directory: &File) -> Result<()> {
    ensure!(
        fs::symlink_metadata(marker)?.is_file(),
        "marca de eliminación inválida"
    );
    directory.sync_all()?;
    match fs::remove_dir_all(marker.with_extension("agy")) {
        Ok(()) => directory.sync_all()?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("no se pudo borrar el perfil de agy"),
    }
    fs::remove_file(marker)?;
    directory.sync_all()?;
    Ok(())
}

fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    reader.take(MAX_LINE + 1).read_until(b'\n', line)?;
    ensure!(
        line.len() as u64 <= MAX_LINE,
        "línea de sesión demasiado grande"
    );
    Ok(line.ends_with(b"\n"))
}

fn write_record(mut writer: impl Write, record: &Record) -> Result<()> {
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")?;
    Ok(())
}

impl Journal {
    pub async fn delete(&self) -> Result<Option<String>> {
        let journal = self.clone();
        tokio::task::spawn_blocking(move || {
            let marker = journal.path.with_extension("deleting");
            ensure!(!marker.try_exists()?, "hay una eliminación pendiente");
            fs::rename(&journal.path, &marker)?;
            // After the rename, startup skips this session and can finish cleanup.
            Ok(finish_deletion(&marker, &journal.lock).err().map(|error| {
                tracing::warn!(%error, "session deletion cleanup pending");
                "Sesión eliminada. Limpieza pendiente al reiniciar.".to_owned()
            }))
        })
        .await?
    }

    pub async fn append(&self, records: Vec<Record>) -> Result<()> {
        let journal = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut writer = std::io::BufWriter::new(journal.file.as_ref());
            for record in records {
                write_record(&mut writer, &record)?;
            }
            writer.flush()?;
            journal.file.sync_data()?;
            Ok(())
        })
        .await?
    }
}
