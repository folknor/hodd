//! A backend driven by a test callback, with a log in call arrival order.

use std::sync::{Mutex, PoisonError};

use super::*;

#[derive(Debug, Clone)]
pub(crate) enum Call {
    List(FileType),
    Read(FileType, Id, u32),
    ReadPartial(FileType, Id, u32, u32),
    Create,
    Write(BackendFile, Id, BytesList),
    WriteNew(FileType, Id, Bytes),
    Remove(FileType, Id),
}

pub(crate) enum Reply {
    List(Vec<(Id, u32)>),
    Bytes(Bytes),
    Written,
}

type Script = dyn Fn(&Call) -> RusticResult<Reply> + Send + Sync;

pub(crate) struct ScriptedBackend {
    script: Box<Script>,
    calls: Mutex<Vec<Call>>,
    expected_count: Option<usize>,
}

impl ScriptedBackend {
    pub(crate) fn new(
        script: impl Fn(&Call) -> RusticResult<Reply> + Send + Sync + 'static,
    ) -> Self {
        Self {
            script: Box::new(script),
            calls: Mutex::default(),
            expected_count: None,
        }
    }

    pub(crate) fn with_call_count(mut self, count: usize) -> Self {
        self.expected_count = Some(count);
        self
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn call(&self, call: &Call) -> RusticResult<Reply> {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.push(call.clone());
        let len = calls.len();
        drop(calls);
        if let Some(count) = self.expected_count {
            assert!(len <= count, "unexpected backend call: {call:?}");
        }
        // A blocked or panicking callback must leave other calls free to proceed.
        (self.script)(call)
    }

    fn read(&self, call: &Call) -> RusticResult<Bytes> {
        match self.call(call)? {
            Reply::Bytes(bytes) => Ok(bytes),
            _ => panic!("expected bytes from backend script"),
        }
    }

    fn write(&self, call: &Call) -> RusticResult<()> {
        match self.call(call)? {
            Reply::Written => Ok(()),
            _ => panic!("expected a write acknowledgement from backend script"),
        }
    }
}

impl Drop for ScriptedBackend {
    fn drop(&mut self) {
        if let Some(count) = self.expected_count
            && !std::thread::panicking()
        {
            let calls = self.calls.get_mut().unwrap_or_else(PoisonError::into_inner);
            assert_eq!(calls.len(), count, "backend calls: {calls:?}");
        }
    }
}

impl ReadBackend for ScriptedBackend {
    fn location(&self) -> String {
        "scripted backend".to_string()
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        match self.call(&Call::List(tpe))? {
            Reply::List(files) => Ok(files),
            _ => panic!("expected a listing from backend script"),
        }
    }

    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        self.read(&Call::Read(tpe, *id, limit))
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.read(&Call::ReadPartial(tpe, *id, offset, length))
    }
}

impl WriteBackend for ScriptedBackend {
    fn create(&self) -> RusticResult<()> {
        self.write(&Call::Create)
    }

    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        self.write(&Call::Write(file, *id, content))
    }

    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        self.write(&Call::WriteNew(tpe, *id, content))
    }

    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        self.write(&Call::Remove(tpe, *id))
    }
}

#[test]
fn records_reads_and_writes_in_call_order() -> anyhow::Result<()> {
    let backend = ScriptedBackend::new(|call| match call {
        Call::Create | Call::Write(..) | Call::WriteNew(..) | Call::Remove(..) => {
            Ok(Reply::Written)
        }
        Call::ReadPartial(_, _, _, _) => Ok(Reply::Bytes(Bytes::from_static(b"abc"))),
        _ => panic!("unexpected backend call: {call:?}"),
    });
    let id = Id::random()?;
    let content = Bytes::from_static(b"abc");
    backend.create()?;
    backend.write_bytes(BackendFile::Snapshot, &id, content.clone().into())?;
    backend.write_new(FileType::Snapshot, &id, content.clone())?;
    assert_eq!(
        backend.read_partial(FileType::Snapshot, &id, 0, 3)?,
        content
    );
    backend.remove(FileType::Snapshot, &id)?;
    let calls = backend.calls();
    let [
        Call::Create,
        Call::Write(BackendFile::Snapshot, written, parts),
        Call::WriteNew(FileType::Snapshot, created, bytes),
        Call::ReadPartial(FileType::Snapshot, read, 0, 3),
        Call::Remove(FileType::Snapshot, removed),
    ] = calls.as_slice()
    else {
        anyhow::bail!("unexpected calls: {calls:?}");
    };
    assert_eq!([*written, *created, *read, *removed], [id; 4]);
    assert_eq!(parts.0.as_slice(), std::slice::from_ref(&content));
    assert_eq!(bytes, &content);
    Ok(())
}
