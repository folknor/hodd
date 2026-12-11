windows_core::link!("kernel32.dll" "system" fn CloseHandle(hobject : HANDLE) -> windows_core::BOOL);
windows_core::link!("ole32.dll" "system" fn CoInitializeEx(pvreserved : LPVOID, dwcoinit : DWORD) -> windows_core::HRESULT);
windows_core::link!("ole32.dll" "system" fn CoInitializeSecurity(psecdesc : PSECURITY_DESCRIPTOR, cauthsvc : LONG, asauthsvc : *const SOLE_AUTHENTICATION_SERVICE, preserved1 : *const core::ffi::c_void, dwauthnlevel : DWORD, dwimplevel : DWORD, pauthlist : *const core::ffi::c_void, dwcapabilities : DWORD, preserved3 : *const core::ffi::c_void) -> windows_core::HRESULT);
windows_core::link!("ole32.dll" "system" fn CoUninitialize());
windows_core::link!("kernel32.dll" "system" fn CreateFileW(lpfilename : windows_core::PCWSTR, dwdesiredaccess : DWORD, dwsharemode : DWORD, lpsecurityattributes : LPSECURITY_ATTRIBUTES, dwcreationdisposition : DWORD, dwflagsandattributes : DWORD, htemplatefile : HANDLE) -> HANDLE);
windows_core::link!("vssapi.dll" "system" fn CreateVssBackupComponentsInternal(ppbackup : *mut *mut core::ffi::c_void) -> windows_core::HRESULT);
windows_core::link!("kernel32.dll" "system" fn DeviceIoControl(hdevice : HANDLE, dwiocontrolcode : DWORD, lpinbuffer : LPVOID, ninbuffersize : DWORD, lpoutbuffer : LPVOID, noutbuffersize : DWORD, lpbytesreturned : LPDWORD, lpoverlapped : LPOVERLAPPED) -> windows_core::BOOL);
windows_core::link!("kernel32.dll" "system" fn FindFirstVolumeMountPointW(lpszrootpathname : windows_core::PCWSTR, lpszvolumemountpoint : windows_core::PWSTR, cchbufferlength : DWORD) -> HANDLE);
windows_core::link!("kernel32.dll" "system" fn FindNextVolumeMountPointW(hfindvolumemountpoint : HANDLE, lpszvolumemountpoint : windows_core::PWSTR, cchbufferlength : DWORD) -> windows_core::BOOL);
windows_core::link!("kernel32.dll" "system" fn FindVolumeMountPointClose(hfindvolumemountpoint : HANDLE) -> windows_core::BOOL);
windows_core::link!("kernel32.dll" "system" fn GetCurrentProcess() -> HANDLE);
windows_core::link!("kernel32.dll" "system" fn GetDriveTypeW(lprootpathname : windows_core::PCWSTR) -> UINT);
windows_core::link!("kernel32.dll" "system" fn GetFileInformationByHandleEx(hfile : HANDLE, fileinformationclass : FILE_INFO_BY_HANDLE_CLASS, lpfileinformation : LPVOID, dwbuffersize : DWORD) -> windows_core::BOOL);
windows_core::link!("kernel32.dll" "system" fn GetFinalPathNameByHandleW(hfile : HANDLE, lpszfilepath : windows_core::PWSTR, cchfilepath : DWORD, dwflags : DWORD) -> DWORD);
windows_core::link!("kernel32.dll" "system" fn GetVolumeNameForVolumeMountPointW(lpszvolumemountpoint : windows_core::PCWSTR, lpszvolumename : windows_core::PWSTR, cchbufferlength : DWORD) -> windows_core::BOOL);
windows_core::link!("kernel32.dll" "system" fn IsWow64Process2(hprocess : HANDLE, pprocessmachine : *mut USHORT, pnativemachine : *mut USHORT) -> windows_core::BOOL);
windows_core::link!("vssapi.dll" "system" fn VssFreeSnapshotPropertiesInternal(pprop : *const VSS_SNAPSHOT_PROP));
pub type COINIT = i32;
pub const COINIT_MULTITHREADED: COINIT = 0;
pub const DRIVE_REMOTE: i32 = 4;
pub type DWORD = u32;
pub const EOAC_NONE: EOLE_AUTHENTICATION_CAPABILITIES = 0;
pub type EOLE_AUTHENTICATION_CAPABILITIES = i32;
pub const ERROR_NO_MORE_FILES: i32 = 18;
pub const E_ACCESSDENIED: windows_core::HRESULT = windows_core::HRESULT(0x80070005_u32 as _);
pub const E_FAIL: windows_core::HRESULT = windows_core::HRESULT(0x80004005_u32 as _);
pub const E_POINTER: windows_core::HRESULT = windows_core::HRESULT(0x80004003_u32 as _);
pub const FILE_ATTRIBUTE_REPARSE_POINT: i32 = 1024;
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FILE_ATTRIBUTE_TAG_INFO {
    pub FileAttributes: DWORD,
    pub ReparseTag: DWORD,
}
pub const FILE_FLAG_BACKUP_SEMANTICS: i32 = 33554432;
pub const FILE_FLAG_OPEN_REPARSE_POINT: i32 = 2097152;
pub type FILE_INFO_BY_HANDLE_CLASS = i32;
pub const FILE_SHARE_DELETE: i32 = 4;
pub const FILE_SHARE_READ: i32 = 1;
pub const FILE_SHARE_WRITE: i32 = 2;
pub const FSCTL_GET_REPARSE_POINT: i32 = 589992;
pub const FileAttributeTagInfo: FILE_INFO_BY_HANDLE_CLASS = 9;
pub type HANDLE = *mut core::ffi::c_void;
pub const IMAGE_FILE_MACHINE_UNKNOWN: i32 = 0;
pub type INT = i32;
pub const INVALID_HANDLE_VALUE: HANDLE = -1 as _;
pub const IO_REPARSE_TAG_MOUNT_POINT: u32 = 2684354563;
windows_core::imp::define_interface!(
    IVssAsync,
    IVssAsync_Vtbl,
    0x507c37b4_cf5b_4e95_b0af_14eb9767467e
);
windows_core::imp::interface_hierarchy!(IVssAsync, windows_core::IUnknown);
impl IVssAsync {
    pub unsafe fn Cancel(&self) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).Cancel)(windows_core::Interface::as_raw(self))
        }
    }
    pub unsafe fn Wait(&self, dwmilliseconds: DWORD) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).Wait)(
                windows_core::Interface::as_raw(self),
                dwmilliseconds,
            )
        }
    }
    pub unsafe fn QueryStatus(
        &self,
        phrresult: *mut windows_core::HRESULT,
        preserved: Option<*mut INT>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).QueryStatus)(
                windows_core::Interface::as_raw(self),
                phrresult as _,
                preserved.unwrap_or(core::mem::zeroed()) as _,
            )
        }
    }
}
#[repr(C)]
pub struct IVssAsync_Vtbl {
    pub base__: windows_core::IUnknown_Vtbl,
    pub Cancel: unsafe extern "system" fn(*mut core::ffi::c_void) -> windows_core::HRESULT,
    pub Wait: unsafe extern "system" fn(*mut core::ffi::c_void, DWORD) -> windows_core::HRESULT,
    pub QueryStatus: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut windows_core::HRESULT,
        *mut INT,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IVssBackupComponents,
    IVssBackupComponents_Vtbl,
    0x665c1d5f_c218_414d_a05d_7fef5f9d5c86
);
windows_core::imp::interface_hierarchy!(IVssBackupComponents, windows_core::IUnknown);
impl IVssBackupComponents {
    pub unsafe fn GetWriterComponentsCount(
        &self,
        pccomponents: *mut UINT,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetWriterComponentsCount)(
                windows_core::Interface::as_raw(self),
                pccomponents as _,
            )
        }
    }
    pub unsafe fn GetWriterComponents(
        &self,
        iwriter: UINT,
        ppwriter: *mut *mut IVssWriterComponentsExt,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetWriterComponents)(
                windows_core::Interface::as_raw(self),
                iwriter,
                ppwriter as _,
            )
        }
    }
    pub unsafe fn InitializeForBackup(
        &self,
        bstrxml: &windows_core::BSTR,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).InitializeForBackup)(
                windows_core::Interface::as_raw(self),
                core::mem::transmute_copy(bstrxml),
            )
        }
    }
    pub unsafe fn SetBackupState(
        &self,
        bselectcomponents: bool,
        bbackupbootablesystemstate: bool,
        backuptype: VSS_BACKUP_TYPE,
        bpartialfilesupport: bool,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).SetBackupState)(
                windows_core::Interface::as_raw(self),
                bselectcomponents,
                bbackupbootablesystemstate,
                backuptype,
                bpartialfilesupport,
            )
        }
    }
    pub unsafe fn InitializeForRestore(
        &self,
        bstrxml: &windows_core::BSTR,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).InitializeForRestore)(
                windows_core::Interface::as_raw(self),
                core::mem::transmute_copy(bstrxml),
            )
        }
    }
    pub unsafe fn SetRestoreState(&self, restoretype: VSS_RESTORE_TYPE) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).SetRestoreState)(
                windows_core::Interface::as_raw(self),
                restoretype,
            )
        }
    }
    pub unsafe fn GatherWriterMetadata(
        &self,
        pasync: *mut Option<IVssAsync>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GatherWriterMetadata)(
                windows_core::Interface::as_raw(self),
                pasync as _,
            )
        }
    }
    pub unsafe fn GetWriterMetadataCount(&self, pcwriters: *mut UINT) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetWriterMetadataCount)(
                windows_core::Interface::as_raw(self),
                pcwriters as _,
            )
        }
    }
    pub unsafe fn GetWriterMetadata(
        &self,
        iwriter: UINT,
        pidinstance: *mut VSS_ID,
        ppmetadata: *mut Option<IVssExamineWriterMetadata>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetWriterMetadata)(
                windows_core::Interface::as_raw(self),
                iwriter,
                pidinstance as _,
                ppmetadata as _,
            )
        }
    }
    pub unsafe fn FreeWriterMetadata(&self) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).FreeWriterMetadata)(
                windows_core::Interface::as_raw(self),
            )
        }
    }
    pub unsafe fn AddComponent<P3, P4>(
        &self,
        instanceid: VSS_ID,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P3,
        wszcomponentname: P4,
    ) -> windows_core::HRESULT
    where
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).AddComponent)(
                windows_core::Interface::as_raw(self),
                instanceid,
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
            )
        }
    }
    pub unsafe fn PrepareForBackup(
        &self,
        ppasync: *mut Option<IVssAsync>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).PrepareForBackup)(
                windows_core::Interface::as_raw(self),
                ppasync as _,
            )
        }
    }
    pub unsafe fn AbortBackup(&self) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).AbortBackup)(windows_core::Interface::as_raw(
                self,
            ))
        }
    }
    pub unsafe fn GatherWriterStatus(
        &self,
        pasync: *mut Option<IVssAsync>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GatherWriterStatus)(
                windows_core::Interface::as_raw(self),
                pasync as _,
            )
        }
    }
    pub unsafe fn GetWriterStatusCount(&self, pcwriters: *mut UINT) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetWriterStatusCount)(
                windows_core::Interface::as_raw(self),
                pcwriters as _,
            )
        }
    }
    pub unsafe fn FreeWriterStatus(&self) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).FreeWriterStatus)(
                windows_core::Interface::as_raw(self),
            )
        }
    }
    pub unsafe fn GetWriterStatus(
        &self,
        iwriter: UINT,
        pidinstance: *mut VSS_ID,
        pidwriter: *mut VSS_ID,
        pbstrwriter: *mut windows_core::BSTR,
        pnstatus: *mut VSS_WRITER_STATE,
        phresultfailure: *mut windows_core::HRESULT,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetWriterStatus)(
                windows_core::Interface::as_raw(self),
                iwriter,
                pidinstance as _,
                pidwriter as _,
                pbstrwriter as _,
                pnstatus as _,
                phresultfailure as _,
            )
        }
    }
    pub unsafe fn SetBackupSucceeded<P3, P4>(
        &self,
        instanceid: VSS_ID,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P3,
        wszcomponentname: P4,
        bsucceded: bool,
    ) -> windows_core::HRESULT
    where
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetBackupSucceeded)(
                windows_core::Interface::as_raw(self),
                instanceid,
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                bsucceded,
            )
        }
    }
    pub unsafe fn SetBackupOptions<P2, P3, P4>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        wszbackupoptions: P4,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetBackupOptions)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                wszbackupoptions.param().abi(),
            )
        }
    }
    pub unsafe fn SetSelectedForRestore<P2, P3>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        bselectedforrestore: bool,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetSelectedForRestore)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                bselectedforrestore,
            )
        }
    }
    pub unsafe fn SetRestoreOptions<P2, P3, P4>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        wszrestoreoptions: P4,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetRestoreOptions)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                wszrestoreoptions.param().abi(),
            )
        }
    }
    pub unsafe fn SetAdditionalRestores<P2, P3>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        badditionalrestores: bool,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetAdditionalRestores)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                badditionalrestores,
            )
        }
    }
    pub unsafe fn SetPreviousBackupStamp<P2, P3, P4>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        wszpreviousbackupstamp: P4,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetPreviousBackupStamp)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                wszpreviousbackupstamp.param().abi(),
            )
        }
    }
    pub unsafe fn SaveAsXML(&self, pbstrxml: *const windows_core::BSTR) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).SaveAsXML)(
                windows_core::Interface::as_raw(self),
                pbstrxml as _,
            )
        }
    }
    pub unsafe fn BackupComplete(&self, ppasync: *mut Option<IVssAsync>) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).BackupComplete)(
                windows_core::Interface::as_raw(self),
                ppasync as _,
            )
        }
    }
    pub unsafe fn AddAlternativeLocationMapping<P2, P3, P4, P5, P7>(
        &self,
        writerid: VSS_ID,
        componenttype: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        wszpath: P4,
        wszfilespec: P5,
        brecursive: bool,
        wszdestination: P7,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
        P5: windows_core::Param<windows_core::PCWSTR>,
        P7: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).AddAlternativeLocationMapping)(
                windows_core::Interface::as_raw(self),
                writerid,
                componenttype,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                wszpath.param().abi(),
                wszfilespec.param().abi(),
                brecursive,
                wszdestination.param().abi(),
            )
        }
    }
    pub unsafe fn AddRestoreSubcomponent<P2, P3, P4, P5>(
        &self,
        writerid: VSS_ID,
        componenttype: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        wszsubcomponentlogicalpath: P4,
        wszsubcomponentname: P5,
        brepair: bool,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
        P5: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).AddRestoreSubcomponent)(
                windows_core::Interface::as_raw(self),
                writerid,
                componenttype,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                wszsubcomponentlogicalpath.param().abi(),
                wszsubcomponentname.param().abi(),
                brepair,
            )
        }
    }
    pub unsafe fn SetFileRestoreStatus<P2, P3>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        status: VSS_FILE_RESTORE_STATUS,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetFileRestoreStatus)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                status,
            )
        }
    }
    pub unsafe fn AddNewTarget<P2, P3, P4, P5, P7>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        wszpath: P4,
        wszfilename: P5,
        brecursive: bool,
        wszalternatepath: P7,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P4: windows_core::Param<windows_core::PCWSTR>,
        P5: windows_core::Param<windows_core::PCWSTR>,
        P7: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).AddNewTarget)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                wszpath.param().abi(),
                wszfilename.param().abi(),
                brecursive,
                wszalternatepath.param().abi(),
            )
        }
    }
    pub unsafe fn SetRangesFilePath<P2, P3, P5>(
        &self,
        writerid: VSS_ID,
        ct: VSS_COMPONENT_TYPE,
        wszlogicalpath: P2,
        wszcomponentname: P3,
        ipartialfile: UINT,
        wszrangesfile: P5,
    ) -> windows_core::HRESULT
    where
        P2: windows_core::Param<windows_core::PCWSTR>,
        P3: windows_core::Param<windows_core::PCWSTR>,
        P5: windows_core::Param<windows_core::PCWSTR>,
    {
        unsafe {
            (windows_core::Interface::vtable(self).SetRangesFilePath)(
                windows_core::Interface::as_raw(self),
                writerid,
                ct,
                wszlogicalpath.param().abi(),
                wszcomponentname.param().abi(),
                ipartialfile,
                wszrangesfile.param().abi(),
            )
        }
    }
    pub unsafe fn PreRestore(&self, ppasync: *mut Option<IVssAsync>) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).PreRestore)(
                windows_core::Interface::as_raw(self),
                ppasync as _,
            )
        }
    }
    pub unsafe fn PostRestore(&self, ppasync: *mut Option<IVssAsync>) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).PostRestore)(
                windows_core::Interface::as_raw(self),
                ppasync as _,
            )
        }
    }
    pub unsafe fn SetContext(&self, lcontext: LONG) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).SetContext)(
                windows_core::Interface::as_raw(self),
                lcontext,
            )
        }
    }
    pub unsafe fn StartSnapshotSet(&self, psnapshotsetid: *mut VSS_ID) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).StartSnapshotSet)(
                windows_core::Interface::as_raw(self),
                psnapshotsetid as _,
            )
        }
    }
    pub unsafe fn AddToSnapshotSet(
        &self,
        pwszvolumename: VSS_PWSZ,
        providerid: VSS_ID,
        pidsnapshot: *mut VSS_ID,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).AddToSnapshotSet)(
                windows_core::Interface::as_raw(self),
                pwszvolumename,
                providerid,
                pidsnapshot as _,
            )
        }
    }
    pub unsafe fn DoSnapshotSet(&self, ppasync: *mut Option<IVssAsync>) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).DoSnapshotSet)(
                windows_core::Interface::as_raw(self),
                ppasync as _,
            )
        }
    }
    pub unsafe fn DeleteSnapshots(
        &self,
        sourceobjectid: VSS_ID,
        esourceobjecttype: VSS_OBJECT_TYPE,
        bforcedelete: bool,
        pldeletedsnapshots: *const LONG,
        pnondeletedsnapshotid: *const VSS_ID,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).DeleteSnapshots)(
                windows_core::Interface::as_raw(self),
                sourceobjectid,
                esourceobjecttype,
                bforcedelete.into(),
                pldeletedsnapshots,
                pnondeletedsnapshotid,
            )
        }
    }
    pub unsafe fn ImportSnapshots(&self, ppasync: *mut Option<IVssAsync>) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).ImportSnapshots)(
                windows_core::Interface::as_raw(self),
                ppasync as _,
            )
        }
    }
    pub unsafe fn BreakSnapshotSet(&self, snapshotsetid: VSS_ID) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).BreakSnapshotSet)(
                windows_core::Interface::as_raw(self),
                snapshotsetid,
            )
        }
    }
    pub unsafe fn GetSnapshotProperties(
        &self,
        snapshotid: VSS_ID,
        pprop: *mut VSS_SNAPSHOT_PROP,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetSnapshotProperties)(
                windows_core::Interface::as_raw(self),
                snapshotid,
                pprop as _,
            )
        }
    }
    pub unsafe fn Query(
        &self,
        queriedobjectid: VSS_ID,
        equeriedobjecttype: VSS_OBJECT_TYPE,
        ereturnedobjectstype: VSS_OBJECT_TYPE,
        ppenum: *const Option<IVssEnumObject>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).Query)(
                windows_core::Interface::as_raw(self),
                queriedobjectid,
                equeriedobjecttype,
                ereturnedobjectstype,
                ppenum as _,
            )
        }
    }
    pub unsafe fn IsVolumeSupported(
        &self,
        providerid: VSS_ID,
        pwszvolumename: VSS_PWSZ,
        pbsupportedbythisprovider: *const windows_core::BOOL,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).IsVolumeSupported)(
                windows_core::Interface::as_raw(self),
                providerid,
                pwszvolumename,
                pbsupportedbythisprovider,
            )
        }
    }
    pub unsafe fn DisableWriterClasses(
        &self,
        rgwriterclassid: *const VSS_ID,
        cclassid: UINT,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).DisableWriterClasses)(
                windows_core::Interface::as_raw(self),
                rgwriterclassid,
                cclassid,
            )
        }
    }
    pub unsafe fn EnableWriterClasses(
        &self,
        rgwriterclassid: *const VSS_ID,
        cclassid: UINT,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).EnableWriterClasses)(
                windows_core::Interface::as_raw(self),
                rgwriterclassid,
                cclassid,
            )
        }
    }
    pub unsafe fn DisableWriterInstances(
        &self,
        rgwriterinstanceid: *const VSS_ID,
        cinstanceid: UINT,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).DisableWriterInstances)(
                windows_core::Interface::as_raw(self),
                rgwriterinstanceid,
                cinstanceid,
            )
        }
    }
    pub unsafe fn ExposeSnapshot(
        &self,
        snapshotid: VSS_ID,
        wszpathfromroot: VSS_PWSZ,
        lattributes: LONG,
        wszexpose: VSS_PWSZ,
        pwszexposed: *mut VSS_PWSZ,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).ExposeSnapshot)(
                windows_core::Interface::as_raw(self),
                snapshotid,
                wszpathfromroot,
                lattributes,
                wszexpose,
                pwszexposed as _,
            )
        }
    }
    pub unsafe fn RevertToSnapshot(
        &self,
        snapshotid: VSS_ID,
        bforcedismount: bool,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).RevertToSnapshot)(
                windows_core::Interface::as_raw(self),
                snapshotid,
                bforcedismount.into(),
            )
        }
    }
    pub unsafe fn QueryRevertStatus(
        &self,
        pwszvolume: VSS_PWSZ,
        ppasync: *mut Option<IVssAsync>,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).QueryRevertStatus)(
                windows_core::Interface::as_raw(self),
                pwszvolume,
                ppasync as _,
            )
        }
    }
}
#[repr(C)]
pub struct IVssBackupComponents_Vtbl {
    pub base__: windows_core::IUnknown_Vtbl,
    pub GetWriterComponentsCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut UINT) -> windows_core::HRESULT,
    pub GetWriterComponents: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        UINT,
        *mut *mut IVssWriterComponentsExt,
    ) -> windows_core::HRESULT,
    pub InitializeForBackup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetBackupState: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        bool,
        bool,
        VSS_BACKUP_TYPE,
        bool,
    ) -> windows_core::HRESULT,
    pub InitializeForRestore: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetRestoreState: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_RESTORE_TYPE,
    ) -> windows_core::HRESULT,
    pub GatherWriterMetadata: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetWriterMetadataCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut UINT) -> windows_core::HRESULT,
    pub GetWriterMetadata: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        UINT,
        *mut VSS_ID,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub FreeWriterMetadata:
        unsafe extern "system" fn(*mut core::ffi::c_void) -> windows_core::HRESULT,
    pub AddComponent: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub PrepareForBackup: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub AbortBackup: unsafe extern "system" fn(*mut core::ffi::c_void) -> windows_core::HRESULT,
    pub GatherWriterStatus: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub GetWriterStatusCount:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut UINT) -> windows_core::HRESULT,
    pub FreeWriterStatus:
        unsafe extern "system" fn(*mut core::ffi::c_void) -> windows_core::HRESULT,
    pub GetWriterStatus: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        UINT,
        *mut VSS_ID,
        *mut VSS_ID,
        *mut *mut core::ffi::c_void,
        *mut VSS_WRITER_STATE,
        *mut windows_core::HRESULT,
    ) -> windows_core::HRESULT,
    pub SetBackupSucceeded: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        bool,
    ) -> windows_core::HRESULT,
    pub SetBackupOptions: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub SetSelectedForRestore: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        bool,
    ) -> windows_core::HRESULT,
    pub SetRestoreOptions: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub SetAdditionalRestores: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        bool,
    ) -> windows_core::HRESULT,
    pub SetPreviousBackupStamp: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub SaveAsXML: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub BackupComplete: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub AddAlternativeLocationMapping: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        bool,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub AddRestoreSubcomponent: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        bool,
    ) -> windows_core::HRESULT,
    pub SetFileRestoreStatus: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        VSS_FILE_RESTORE_STATUS,
    ) -> windows_core::HRESULT,
    pub AddNewTarget: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        bool,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub SetRangesFilePath: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_COMPONENT_TYPE,
        windows_core::PCWSTR,
        windows_core::PCWSTR,
        UINT,
        windows_core::PCWSTR,
    ) -> windows_core::HRESULT,
    pub PreRestore: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub PostRestore: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub SetContext:
        unsafe extern "system" fn(*mut core::ffi::c_void, LONG) -> windows_core::HRESULT,
    pub StartSnapshotSet:
        unsafe extern "system" fn(*mut core::ffi::c_void, *mut VSS_ID) -> windows_core::HRESULT,
    pub AddToSnapshotSet: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_PWSZ,
        VSS_ID,
        *mut VSS_ID,
    ) -> windows_core::HRESULT,
    pub DoSnapshotSet: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub DeleteSnapshots: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_OBJECT_TYPE,
        windows_core::BOOL,
        *const LONG,
        *const VSS_ID,
    ) -> windows_core::HRESULT,
    pub ImportSnapshots: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub BreakSnapshotSet:
        unsafe extern "system" fn(*mut core::ffi::c_void, VSS_ID) -> windows_core::HRESULT,
    pub GetSnapshotProperties: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        *mut VSS_SNAPSHOT_PROP,
    ) -> windows_core::HRESULT,
    pub Query: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_OBJECT_TYPE,
        VSS_OBJECT_TYPE,
        *const *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
    pub IsVolumeSupported: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_PWSZ,
        *const windows_core::BOOL,
    ) -> windows_core::HRESULT,
    pub DisableWriterClasses: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const VSS_ID,
        UINT,
    ) -> windows_core::HRESULT,
    pub EnableWriterClasses: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const VSS_ID,
        UINT,
    ) -> windows_core::HRESULT,
    pub DisableWriterInstances: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const VSS_ID,
        UINT,
    ) -> windows_core::HRESULT,
    pub ExposeSnapshot: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        VSS_PWSZ,
        LONG,
        VSS_PWSZ,
        *mut VSS_PWSZ,
    ) -> windows_core::HRESULT,
    pub RevertToSnapshot: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_ID,
        windows_core::BOOL,
    ) -> windows_core::HRESULT,
    pub QueryRevertStatus: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        VSS_PWSZ,
        *mut *mut core::ffi::c_void,
    ) -> windows_core::HRESULT,
}
windows_core::imp::define_interface!(
    IVssEnumObject,
    IVssEnumObject_Vtbl,
    0xae1c7110_2f60_11d3_8a39_00c04f72d8e3
);
windows_core::imp::interface_hierarchy!(IVssEnumObject, windows_core::IUnknown);
#[repr(C)]
pub struct IVssEnumObject_Vtbl {
    pub base__: windows_core::IUnknown_Vtbl,
    Next: usize,
    Skip: usize,
    Reset: usize,
    Clone: usize,
}
windows_core::imp::define_interface!(
    IVssExamineWriterMetadata,
    IVssExamineWriterMetadata_Vtbl,
    0x902fcf7f_b7fd_42f8_81f1_b2e400b1e5bd
);
windows_core::imp::interface_hierarchy!(IVssExamineWriterMetadata, windows_core::IUnknown);
impl IVssExamineWriterMetadata {
    pub unsafe fn GetIdentity(
        &self,
        pidinstance: *mut VSS_ID,
        pidwriter: *mut VSS_ID,
        pbstrwritername: *mut windows_core::BSTR,
        pusage: *mut VSS_USAGE_TYPE,
        psource: *mut VSS_SOURCE_TYPE,
    ) -> windows_core::HRESULT {
        unsafe {
            (windows_core::Interface::vtable(self).GetIdentity)(
                windows_core::Interface::as_raw(self),
                pidinstance as _,
                pidwriter as _,
                pbstrwritername as _,
                pusage as _,
                psource as _,
            )
        }
    }
}
#[repr(C)]
pub struct IVssExamineWriterMetadata_Vtbl {
    pub base__: windows_core::IUnknown_Vtbl,
    pub GetIdentity: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *mut VSS_ID,
        *mut VSS_ID,
        *mut *mut core::ffi::c_void,
        *mut VSS_USAGE_TYPE,
        *mut VSS_SOURCE_TYPE,
    ) -> windows_core::HRESULT,
    GetFileCounts: usize,
    GetIncludeFile: usize,
    GetExcludeFile: usize,
    GetComponent: usize,
    GetRestoreMethod: usize,
    GetAlternateLocationMapping: usize,
    GetBackupSchema: usize,
    GetDocument: usize,
    SaveAsXML: usize,
    LoadFromXML: usize,
}
windows_core::imp::define_interface!(IVssWriterComponents, IVssWriterComponents_Vtbl);
#[repr(C)]
pub struct IVssWriterComponents_Vtbl {
    GetComponentCount: usize,
    GetWriterInfo: usize,
    GetComponent: usize,
}
#[repr(C)]
pub struct IVssWriterComponentsExt {
    base0: *const core::ffi::c_void,
    base1: *const core::ffi::c_void,
}
impl IVssWriterComponentsExt {
    pub fn base0(&self) -> windows_core::InterfaceRef<'_, IVssWriterComponents> {
        unsafe {
            windows_core::InterfaceRef::from_raw(core::ptr::NonNull::new_unchecked(
                core::ptr::addr_of!(self.base0).cast_mut().cast(),
            ))
        }
    }
    pub fn base1(&self) -> windows_core::InterfaceRef<'_, windows_core::IUnknown> {
        unsafe {
            windows_core::InterfaceRef::from_raw(core::ptr::NonNull::new_unchecked(
                core::ptr::addr_of!(self.base1).cast_mut().cast(),
            ))
        }
    }
}
pub type LONG = i32;
pub type LPDWORD = *mut u32;
pub type LPOVERLAPPED = *mut OVERLAPPED;
pub type LPSECURITY_ATTRIBUTES = *mut SECURITY_ATTRIBUTES;
pub type LPVOID = *mut core::ffi::c_void;
pub const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: i32 = 16384;
pub type OLECHAR = u16;
pub const OPEN_EXISTING: i32 = 3;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OVERLAPPED {
    pub Internal: ULONG_PTR,
    pub InternalHigh: ULONG_PTR,
    pub Anonymous: OVERLAPPED_0,
    pub hEvent: HANDLE,
}
impl Default for OVERLAPPED {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy)]
pub union OVERLAPPED_0 {
    pub Anonymous: OVERLAPPED_0_0,
    pub Pointer: PVOID,
}
impl Default for OVERLAPPED_0 {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OVERLAPPED_0_0 {
    pub Offset: DWORD,
    pub OffsetHigh: DWORD,
}
pub type PSECURITY_DESCRIPTOR = *mut core::ffi::c_void;
pub type PVOID = *mut core::ffi::c_void;
pub const RPC_C_AUTHN_LEVEL_PKT_PRIVACY: i32 = 6;
pub const RPC_C_IMP_LEVEL_IDENTIFY: i32 = 2;
pub const RPC_E_CHANGED_MODE: windows_core::HRESULT = windows_core::HRESULT(0x80010106_u32 as _);
pub const RPC_E_TOO_LATE: windows_core::HRESULT = windows_core::HRESULT(0x80010119_u32 as _);
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SECURITY_ATTRIBUTES {
    pub nLength: DWORD,
    pub lpSecurityDescriptor: LPVOID,
    pub bInheritHandle: windows_core::BOOL,
}
impl Default for SECURITY_ATTRIBUTES {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct SOLE_AUTHENTICATION_SERVICE {
    pub dwAuthnSvc: DWORD,
    pub dwAuthzSvc: DWORD,
    pub pPrincipalName: *mut OLECHAR,
    pub hr: windows_core::HRESULT,
}
impl Default for SOLE_AUTHENTICATION_SERVICE {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}
pub const S_FALSE: windows_core::HRESULT = windows_core::HRESULT(0x1_u32 as _);
pub const S_OK: windows_core::HRESULT = windows_core::HRESULT(0x0_u32 as _);
pub type UINT = u32;
pub type ULONG_PTR = usize;
pub type USHORT = u16;
pub const VOLUME_NAME_GUID: i32 = 1;
pub type VSS_BACKUP_TYPE = i32;
pub const VSS_BT_COPY: VSS_BACKUP_TYPE = 5;
pub const VSS_BT_DIFFERENTIAL: VSS_BACKUP_TYPE = 3;
pub const VSS_BT_FULL: VSS_BACKUP_TYPE = 1;
pub const VSS_BT_INCREMENTAL: VSS_BACKUP_TYPE = 2;
pub const VSS_BT_LOG: VSS_BACKUP_TYPE = 4;
pub const VSS_BT_OTHER: VSS_BACKUP_TYPE = 6;
pub const VSS_BT_UNDEFINED: VSS_BACKUP_TYPE = 0;
pub type VSS_COMPONENT_TYPE = i32;
pub const VSS_CTX_ALL: VSS_SNAPSHOT_CONTEXT = -1;
pub const VSS_CTX_APP_ROLLBACK: VSS_SNAPSHOT_CONTEXT = 9;
pub const VSS_CTX_BACKUP: VSS_SNAPSHOT_CONTEXT = 0;
pub const VSS_CTX_CLIENT_ACCESSIBLE: VSS_SNAPSHOT_CONTEXT = 29;
pub const VSS_CTX_CLIENT_ACCESSIBLE_WRITERS: VSS_SNAPSHOT_CONTEXT = 13;
pub const VSS_CTX_FILE_SHARE_BACKUP: VSS_SNAPSHOT_CONTEXT = 16;
pub const VSS_CTX_NAS_ROLLBACK: VSS_SNAPSHOT_CONTEXT = 25;
pub const VSS_E_BAD_STATE: windows_core::HRESULT = windows_core::HRESULT(0x80042301_u32 as _);
pub const VSS_E_FLUSH_WRITES_TIMEOUT: windows_core::HRESULT =
    windows_core::HRESULT(0x80042313_u32 as _);
pub const VSS_E_HOLD_WRITES_TIMEOUT: windows_core::HRESULT =
    windows_core::HRESULT(0x80042314_u32 as _);
pub const VSS_E_INSUFFICIENT_STORAGE: windows_core::HRESULT =
    windows_core::HRESULT(0x8004231F_u32 as _);
pub const VSS_E_MAXIMUM_NUMBER_OF_SNAPSHOTS_REACHED: windows_core::HRESULT =
    windows_core::HRESULT(0x80042317_u32 as _);
pub const VSS_E_MAXIMUM_NUMBER_OF_VOLUMES_REACHED: windows_core::HRESULT =
    windows_core::HRESULT(0x80042312_u32 as _);
pub const VSS_E_NOT_SUPPORTED: windows_core::HRESULT = windows_core::HRESULT(0x8004232F_u32 as _);
pub const VSS_E_OBJECT_NOT_FOUND: windows_core::HRESULT =
    windows_core::HRESULT(0x80042308_u32 as _);
pub const VSS_E_PROVIDER_VETO: windows_core::HRESULT = windows_core::HRESULT(0x80042306_u32 as _);
pub const VSS_E_SNAPSHOT_SET_IN_PROGRESS: windows_core::HRESULT =
    windows_core::HRESULT(0x80042316_u32 as _);
pub const VSS_E_UNEXPECTED: windows_core::HRESULT = windows_core::HRESULT(0x80042302_u32 as _);
pub const VSS_E_UNEXPECTED_PROVIDER_ERROR: windows_core::HRESULT =
    windows_core::HRESULT(0x8004230F_u32 as _);
pub const VSS_E_UNEXPECTED_WRITER_ERROR: windows_core::HRESULT =
    windows_core::HRESULT(0x80042315_u32 as _);
pub const VSS_E_UNSELECTED_VOLUME: windows_core::HRESULT =
    windows_core::HRESULT(0x8004232A_u32 as _);
pub const VSS_E_VOLUME_NOT_LOCAL: windows_core::HRESULT =
    windows_core::HRESULT(0x8004232D_u32 as _);
pub const VSS_E_VOLUME_NOT_SUPPORTED: windows_core::HRESULT =
    windows_core::HRESULT(0x8004230C_u32 as _);
pub const VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER: windows_core::HRESULT =
    windows_core::HRESULT(0x8004230E_u32 as _);
pub const VSS_E_WRITERERROR_INCONSISTENTSNAPSHOT: windows_core::HRESULT =
    windows_core::HRESULT(0x800423F0_u32 as _);
pub const VSS_E_WRITERERROR_NONRETRYABLE: windows_core::HRESULT =
    windows_core::HRESULT(0x800423F4_u32 as _);
pub const VSS_E_WRITERERROR_OUTOFRESOURCES: windows_core::HRESULT =
    windows_core::HRESULT(0x800423F1_u32 as _);
pub const VSS_E_WRITERERROR_PARTIAL_FAILURE: windows_core::HRESULT =
    windows_core::HRESULT(0x80042336_u32 as _);
pub const VSS_E_WRITERERROR_RECOVERY_FAILED: windows_core::HRESULT =
    windows_core::HRESULT(0x800423F5_u32 as _);
pub const VSS_E_WRITERERROR_RETRYABLE: windows_core::HRESULT =
    windows_core::HRESULT(0x800423F3_u32 as _);
pub const VSS_E_WRITERERROR_TIMEOUT: windows_core::HRESULT =
    windows_core::HRESULT(0x800423F2_u32 as _);
pub const VSS_E_WRITER_INFRASTRUCTURE: windows_core::HRESULT =
    windows_core::HRESULT(0x80042318_u32 as _);
pub const VSS_E_WRITER_NOT_RESPONDING: windows_core::HRESULT =
    windows_core::HRESULT(0x80042319_u32 as _);
pub const VSS_E_WRITER_STATUS_NOT_AVAILABLE: windows_core::HRESULT =
    windows_core::HRESULT(0x80042409_u32 as _);
pub type VSS_FILE_RESTORE_STATUS = i32;
pub type VSS_ID = windows_core::GUID;
pub const VSS_OBJECT_NONE: VSS_OBJECT_TYPE = 1;
pub const VSS_OBJECT_PROVIDER: VSS_OBJECT_TYPE = 4;
pub const VSS_OBJECT_SNAPSHOT: VSS_OBJECT_TYPE = 3;
pub const VSS_OBJECT_SNAPSHOT_SET: VSS_OBJECT_TYPE = 2;
pub type VSS_OBJECT_TYPE = i32;
pub const VSS_OBJECT_TYPE_COUNT: VSS_OBJECT_TYPE = 5;
pub const VSS_OBJECT_UNKNOWN: VSS_OBJECT_TYPE = 0;
pub type VSS_PWSZ = *mut u16;
pub type VSS_RESTORE_TYPE = i32;
pub type VSS_SNAPSHOT_CONTEXT = i32;
#[repr(C, packed(8))]
#[derive(Clone, Copy)]
pub struct VSS_SNAPSHOT_PROP {
    pub m_SnapshotId: VSS_ID,
    pub m_SnapshotSetId: VSS_ID,
    pub m_lSnapshotsCount: LONG,
    pub m_pwszSnapshotDeviceObject: VSS_PWSZ,
    pub m_pwszOriginalVolumeName: VSS_PWSZ,
    pub m_pwszOriginatingMachine: VSS_PWSZ,
    pub m_pwszServiceMachine: VSS_PWSZ,
    pub m_pwszExposedName: VSS_PWSZ,
    pub m_pwszExposedPath: VSS_PWSZ,
    pub m_ProviderId: VSS_ID,
    pub m_lSnapshotAttributes: LONG,
    pub m_tsCreationTimestamp: VSS_TIMESTAMP,
    pub m_eStatus: VSS_SNAPSHOT_STATE,
}
impl Default for VSS_SNAPSHOT_PROP {
    fn default() -> Self {
        unsafe { core::mem::zeroed() }
    }
}
pub type VSS_SNAPSHOT_STATE = i32;
pub type VSS_SOURCE_TYPE = i32;
pub const VSS_S_ASYNC_CANCELLED: windows_core::HRESULT = windows_core::HRESULT(0x4230B_u32 as _);
pub const VSS_S_ASYNC_FINISHED: windows_core::HRESULT = windows_core::HRESULT(0x4230A_u32 as _);
pub const VSS_S_ASYNC_PENDING: windows_core::HRESULT = windows_core::HRESULT(0x42309_u32 as _);
pub type VSS_TIMESTAMP = i64;
pub type VSS_USAGE_TYPE = i32;
pub type VSS_WRITER_STATE = i32;
pub const VSS_WS_COUNT: VSS_WRITER_STATE = 16;
pub const VSS_WS_FAILED_AT_BACKUPSHUTDOWN: VSS_WRITER_STATE = 15;
pub const VSS_WS_FAILED_AT_BACKUP_COMPLETE: VSS_WRITER_STATE = 12;
pub const VSS_WS_FAILED_AT_FREEZE: VSS_WRITER_STATE = 9;
pub const VSS_WS_FAILED_AT_IDENTIFY: VSS_WRITER_STATE = 6;
pub const VSS_WS_FAILED_AT_POST_RESTORE: VSS_WRITER_STATE = 14;
pub const VSS_WS_FAILED_AT_POST_SNAPSHOT: VSS_WRITER_STATE = 11;
pub const VSS_WS_FAILED_AT_PREPARE_BACKUP: VSS_WRITER_STATE = 7;
pub const VSS_WS_FAILED_AT_PREPARE_SNAPSHOT: VSS_WRITER_STATE = 8;
pub const VSS_WS_FAILED_AT_PRE_RESTORE: VSS_WRITER_STATE = 13;
pub const VSS_WS_FAILED_AT_THAW: VSS_WRITER_STATE = 10;
pub const VSS_WS_STABLE: VSS_WRITER_STATE = 1;
pub const VSS_WS_UNKNOWN: VSS_WRITER_STATE = 0;
pub const VSS_WS_WAITING_FOR_BACKUP_COMPLETE: VSS_WRITER_STATE = 5;
pub const VSS_WS_WAITING_FOR_FREEZE: VSS_WRITER_STATE = 2;
pub const VSS_WS_WAITING_FOR_POST_SNAPSHOT: VSS_WRITER_STATE = 4;
pub const VSS_WS_WAITING_FOR_THAW: VSS_WRITER_STATE = 3;
