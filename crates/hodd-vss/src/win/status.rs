//! Writer inventory and status gathering.

use windows_core::{BSTR, GUID, HRESULT};

use super::com::{Budget, hres, run_async};
use super::sys::*;
use crate::error::{Error, ErrorKind, set_label};
use crate::types::{Guid, Phase, StatusReport, WriterIdentity, WriterState, WriterStatus};

// Reserve for a typical writer set, then grow only as VSS returns actual rows.
const WRITER_INITIAL_CAPACITY: u32 = 64;

pub(crate) fn guid(g: &GUID) -> Guid {
    Guid {
        data1: g.data1,
        data2: g.data2,
        data3: g.data3,
        data4: g.data4,
    }
}

/// Runs `f` and then always calls `free`. A failure of `free` is only logged, not a
/// [`crate::CleanupIssue`]: it leaves nothing on the host, since the memory and whatever
/// requester state goes with it end with the requester, and a later gather it breaks reports
/// its own error. As a cleanup issue it would call a finished release a failed one.
fn with_free<T>(
    c: &IVssBackupComponents,
    op: &'static str,
    context: &str,
    free: unsafe fn(&IVssBackupComponents) -> HRESULT,
    f: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    struct Free<'a> {
        components: &'a IVssBackupComponents,
        op: &'static str,
        context: &'a str,
        free: unsafe fn(&IVssBackupComponents) -> HRESULT,
    }
    impl Drop for Free<'_> {
        fn drop(&mut self) {
            // SAFETY: live interface; the free call is valid after a successful gather.
            let hr = unsafe { (self.free)(self.components) };
            if hr.is_err() {
                log::warn!("{} failed {}: {}", self.op, self.context, hres(hr));
            }
        }
    }
    let _free = Free {
        components: c,
        op,
        context,
        free,
    };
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
        "after the writer inventory",
        IVssBackupComponents::FreeWriterMetadata,
        || {
            let mut count = 0u32;
            // SAFETY: valid out pointer.
            budget.call("GetWriterMetadataCount", || unsafe {
                c.GetWriterMetadataCount(&mut count)
            })?;
            let mut out = Vec::with_capacity(count.min(WRITER_INITIAL_CAPACITY) as usize);
            for i in 0..count {
                let mut instance = GUID::zeroed();
                let mut examine: Option<IVssExamineWriterMetadata> = None;
                // SAFETY: valid out pointers.
                budget.call("GetWriterMetadata", || unsafe {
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
                // SAFETY: valid out pointers; `examine` released at end of scope.
                budget.call("GetIdentity", || unsafe {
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
    set_id: Guid,
) -> StatusReport {
    let mut rows = Vec::new();
    match gather(c, budget, phase, set_id, &mut rows) {
        Ok(()) => StatusReport::Collected(rows),
        Err(e) if rows.is_empty() => StatusReport::Unavailable(e),
        Err(e) => StatusReport::Incomplete(rows, e),
    }
}

fn gather(
    c: &IVssBackupComponents,
    budget: &Budget,
    phase: Phase,
    set_id: Guid,
    out: &mut Vec<WriterStatus>,
) -> Result<(), Error> {
    // SAFETY: live interface, valid out pointer.
    run_async(budget, "GatherWriterStatus", |p| unsafe {
        c.GatherWriterStatus(p)
    })?
    .into_result("GatherWriterStatus")?;
    with_free(
        c,
        "FreeWriterStatus",
        &format!("after the {phase} check of {}", set_label(set_id)),
        IVssBackupComponents::FreeWriterStatus,
        || {
            let mut count = 0u32;
            // SAFETY: valid out pointer.
            budget.call("GetWriterStatusCount", || unsafe {
                c.GetWriterStatusCount(&mut count)
            })?;
            out.reserve(count.min(WRITER_INITIAL_CAPACITY) as usize);
            for i in 0..count {
                let (mut inst, mut class, mut name) = (GUID::zeroed(), GUID::zeroed(), BSTR::new());
                let mut state: VSS_WRITER_STATE = 0;
                let mut failure = HRESULT(0);
                // SAFETY: valid out pointers.
                budget.call("GetWriterStatus", || unsafe {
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
            Ok(())
        },
    )
}
