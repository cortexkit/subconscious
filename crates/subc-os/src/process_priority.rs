//! Leaves the low priority with which Windows' Task Scheduler starts a program.

use std::io;
use std::mem::size_of;

use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetPriorityClass, GetProcessInformation, ProcessMemoryPriority,
    SetPriorityClass, SetProcessInformation, BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
    MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_NORMAL, NORMAL_PRIORITY_CLASS,
};

const PROCESS_IO_PRIORITY: u32 = 33;
const IO_PRIORITY_NORMAL: u32 = 2;

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process: *mut std::ffi::c_void,
        class: u32,
        information: *mut std::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtSetInformationProcess(
        process: *mut std::ffi::c_void,
        class: u32,
        information: *const std::ffi::c_void,
        length: u32,
    ) -> i32;
}

/// The three priorities of a process that Task Scheduler lowers together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessPriority {
    /// Processor: a priority class of Win32.
    pub class: u32,
    /// Disk: 0 very low, 1 low, 2 normal.
    pub io: u32,
    /// How long its memory stays: 1 to 5, and 5 is normal.
    pub memory: u32,
}

/// Raise this process to the priorities of an ordinary program, and return
/// what it had before and has now. Values that are higher already stay.
///
/// Task Scheduler starts a task below normal unless its definition says
/// otherwise, and child processes inherit that. A busy computer then leaves the
/// service and all its modules hardly any time. Call at startup, before
/// spawning children.
pub fn leave_background_priority() -> io::Result<(ProcessPriority, ProcessPriority)> {
    let before = current()?;
    let mut first_error = None;
    // One refusal must not keep the others from being raised.
    let mut keep = |result: io::Result<()>| {
        if let Err(error) = result {
            first_error.get_or_insert(error);
        }
    };
    if matches!(
        before.class,
        BELOW_NORMAL_PRIORITY_CLASS | IDLE_PRIORITY_CLASS
    ) {
        keep(set_class());
    }
    if before.io < IO_PRIORITY_NORMAL {
        keep(set_io());
    }
    if before.memory < MEMORY_PRIORITY_NORMAL {
        keep(set_memory());
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok((before, current()?)),
    }
}

fn status(status: i32) -> io::Result<()> {
    if status >= 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("NTSTATUS {status:#010x}")))
    }
}

fn success(result: i32) -> io::Result<()> {
    if result != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[allow(unsafe_code)]
fn current() -> io::Result<ProcessPriority> {
    // SAFETY: the pseudo handle of this process is always valid, and each
    // buffer is live, writable and passed with its own size.
    unsafe {
        let process = GetCurrentProcess();
        let class = GetPriorityClass(process);
        if class == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut io = 0_u32;
        status(NtQueryInformationProcess(
            process,
            PROCESS_IO_PRIORITY,
            std::ptr::from_mut(&mut io).cast(),
            size_of::<u32>() as u32,
            std::ptr::null_mut(),
        ))?;
        let mut memory = MEMORY_PRIORITY_INFORMATION { MemoryPriority: 0 };
        success(GetProcessInformation(
            process,
            ProcessMemoryPriority,
            std::ptr::from_mut(&mut memory).cast(),
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        ))?;
        Ok(ProcessPriority {
            class,
            io,
            memory: memory.MemoryPriority,
        })
    }
}

#[allow(unsafe_code)]
fn set_class() -> io::Result<()> {
    // SAFETY: the pseudo handle of this process is always valid.
    success(unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) })
}

#[allow(unsafe_code)]
fn set_io() -> io::Result<()> {
    // SAFETY: as above, and the kernel only reads the live value.
    status(unsafe {
        NtSetInformationProcess(
            GetCurrentProcess(),
            PROCESS_IO_PRIORITY,
            std::ptr::from_ref(&IO_PRIORITY_NORMAL).cast(),
            size_of::<u32>() as u32,
        )
    })
}

#[allow(unsafe_code)]
fn set_memory() -> io::Result<()> {
    let normal = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: MEMORY_PRIORITY_NORMAL,
    };
    // SAFETY: as above, and the kernel only reads the live value.
    success(unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessMemoryPriority,
            std::ptr::from_ref(&normal).cast(),
            size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const WORKER: &str = "SUBC_PROCESS_PRIORITY_TEST_WORKER";
    const NAME: &str = "process_priority::tests::a_task_scheduler_start_ends_with_the_priorities_of_an_ordinary_program";

    const ORDINARY: ProcessPriority = ProcessPriority {
        class: NORMAL_PRIORITY_CLASS,
        io: IO_PRIORITY_NORMAL,
        memory: MEMORY_PRIORITY_NORMAL,
    };

    fn worker(role: &str, flags: u32) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(WORKER, role)
            .creation_flags(flags)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// The priorities belong to the process, so each step has its own.
    #[test]
    #[allow(unsafe_code)]
    fn a_task_scheduler_start_ends_with_the_priorities_of_an_ordinary_program() {
        match std::env::var(WORKER).as_deref() {
            Ok("child") => assert_eq!(current().unwrap(), ORDINARY),
            Ok("service") => {
                // What Task Scheduler gives a task with its default priority.
                let low = 1_u32;
                let memory = MEMORY_PRIORITY_INFORMATION { MemoryPriority: 2 };
                // SAFETY: the pseudo handle is valid, and the kernel only reads
                // the live values.
                unsafe {
                    status(NtSetInformationProcess(
                        GetCurrentProcess(),
                        PROCESS_IO_PRIORITY,
                        std::ptr::from_ref(&low).cast(),
                        4,
                    ))
                    .unwrap();
                    success(SetProcessInformation(
                        GetCurrentProcess(),
                        ProcessMemoryPriority,
                        std::ptr::from_ref(&memory).cast(),
                        4,
                    ))
                    .unwrap();
                }
                let (before, now) = leave_background_priority().unwrap();
                assert_eq!(
                    before,
                    ProcessPriority {
                        class: BELOW_NORMAL_PRIORITY_CLASS,
                        io: 1,
                        memory: 2,
                    }
                );
                assert_eq!(now, ORDINARY);
                worker("child", 0);
            }
            _ => worker("service", BELOW_NORMAL_PRIORITY_CLASS),
        }
    }
}
