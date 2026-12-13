//! Writer inventory and status gathering.

use windows_core::{BSTR, GUID, HRESULT};

use super::com::{Budget, check, hres, run_async};
use super::sys::*;
use crate::error::{Error, ErrorKind};
use crate::types::{Guid, Phase, StatusReport, WriterIdentity, WriterState, WriterStatus};

pub(crate) fn guid(g: &GUID) -> Guid {
    Guid {
        data1: g.data1,
        data2: g.data2,
        data3: g.data3,
        data4: g.data4,
    }
}

/// Runs `f` and then always calls `free` (records failures of `free` only in the log).
fn with_free<T>(
    c: &IVssBackupComponents,
    op: &'static str,
    free: unsafe fn(&IVssBackupComponents) -> HRESULT,
    f: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    struct Free<'a>(
        &'a IVssBackupComponents,
        &'static str,
        unsafe fn(&IVssBackupComponents) -> HRESULT,
    );
    impl Drop for Free<'_> {
        fn drop(&mut self) {
            // SAFETY: live interface; the free call is valid after a successful gather.
            let hr = unsafe { (self.2)(self.0) };
            if hr.is_err() {
                log::warn!("{} failed: {}", self.1, hres(hr));
            }
        }
    }
    let _free = Free(c, op, free);
    f()
}

/// Build the inventory from writer metadata. A writer that failed Identify can drop
/// out before a status gather, so check required selectors against the inventory.
pub(crate) fn inventory(
    c: &IVssBackupComponents,
    budget: &Budget,
) -> Result<Vec<WriterIdentity>, Error> {
    // SAFETY: live interface, valid out pointer.
    run_async(budget, "GatherWriterMetadata", |p| unsafe {
        c.GatherWriterMetadata(p)
    })?
    .into_result("GatherWriterMetadata")?;
    with_free(
        c,
        "FreeWriterMetadata",
        IVssBackupComponents::FreeWriterMetadata,
        || {
            let mut count = 0u32;
            budget.check("GetWriterMetadataCount")?;
            // SAFETY: valid out pointer.
            check("GetWriterMetadataCount", unsafe {
                c.GetWriterMetadataCount(&mut count)
            })?;
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let mut instance = GUID::zeroed();
                let mut examine: Option<IVssExamineWriterMetadata> = None;
                budget.check("GetWriterMetadata")?;
                // SAFETY: valid out pointers.
                check("GetWriterMetadata", unsafe {
                    c.GetWriterMetadata(i, &mut instance, &mut examine)
                })?;
                // Skipping this slot would also hide the writer from phase checks.
                // A successful call with a null interface is untested on Windows.
                let examine = examine.ok_or(ErrorKind::Com {
                    op: "GetWriterMetadata",
                    hr: hres(E_POINTER),
                })?;
                let (mut inst, mut class, mut name) = (GUID::zeroed(), GUID::zeroed(), BSTR::new());
                let (mut usage, mut source) = (0, 0);
                budget.check("GetIdentity")?;
                // SAFETY: valid out pointers; `examine` released at end of scope.
                check("GetIdentity", unsafe {
                    examine.GetIdentity(&mut inst, &mut class, &mut name, &mut usage, &mut source)
                })?;
                out.push(WriterIdentity {
                    instance_id: guid(&inst),
                    class_id: guid(&class),
                    name: String::from_utf16_lossy(&name),
                });
            }
            Ok(out)
        },
    )
}

/// GatherWriterStatus → statuses for `phase`. Failure means health is *unknown*.
pub(crate) fn check_status(
    c: &IVssBackupComponents,
    budget: &Budget,
    phase: Phase,
) -> StatusReport {
    match gather(c, budget, phase) {
        Ok(list) => StatusReport::Collected(list),
        Err(e) => StatusReport::Unavailable(e),
    }
}

fn gather(
    c: &IVssBackupComponents,
    budget: &Budget,
    phase: Phase,
) -> Result<Vec<WriterStatus>, Error> {
    // SAFETY: live interface, valid out pointer.
    run_async(budget, "GatherWriterStatus", |p| unsafe {
        c.GatherWriterStatus(p)
    })?
    .into_result("GatherWriterStatus")?;
    with_free(
        c,
        "FreeWriterStatus",
        IVssBackupComponents::FreeWriterStatus,
        || {
            let mut count = 0u32;
            budget.check("GetWriterStatusCount")?;
            // SAFETY: valid out pointer.
            check("GetWriterStatusCount", unsafe {
                c.GetWriterStatusCount(&mut count)
            })?;
            let mut out = Vec::with_capacity(count as usize);
            for i in 0..count {
                let (mut inst, mut class, mut name) = (GUID::zeroed(), GUID::zeroed(), BSTR::new());
                let mut state: VSS_WRITER_STATE = 0;
                let mut failure = HRESULT(0);
                budget.check("GetWriterStatus")?;
                // SAFETY: valid out pointers.
                check("GetWriterStatus", unsafe {
                    c.GetWriterStatus(
                        i,
                        &mut inst,
                        &mut class,
                        &mut name,
                        &mut state,
                        &mut failure,
                    )
                })?;
                out.push(WriterStatus {
                    phase,
                    identity: WriterIdentity {
                        instance_id: guid(&inst),
                        class_id: guid(&class),
                        name: String::from_utf16_lossy(&name),
                    },
                    state: WriterState::from_raw(state),
                    raw_state: state,
                    failure: hres(failure),
                    consistency_unverified: false,
                });
            }
            Ok(out)
        },
    )
}
