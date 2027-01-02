# Changelog

## 0.1.107

- On Linux, a process that ends while a group is being read no longer fails the whole read (`invalid /proc/<pid>/stat process-group field`). It counts as gone.

## 0.1.106

- Start updates outside the service’s process group or job, with a selected environment.

## 0.1.105

- Add `tokio_spawn_passing`: a child gets chosen descriptors, and no other child of the process can receive them.
- On macOS, `clone_or_copy_private_at` makes the first write itself, into the copy. The program that goes on with the original no longer waits for it.

## 0.1.104

- Make private file copies without following links. Use a copy-on-write clone when the filesystem supports it on macOS or Linux.

## 0.1.103

- Check a connection opener's process for Seatbelt, Linux confinement markers or an AppContainer token without trusting a reused PID.

## 0.1.102

- On Windows, `process_priority::leave_background_priority` raises a process that Task Scheduler started below normal to the processor, disk and memory priority of an ordinary program.
- On macOS and Linux, the service can raise the open-file limit inherited by its modules without changing the system's hard limit.

## 0.1.101

- `open_directory_nofollow_all` and `open_regular_nofollow_all` need no read permission on the folders on the way, only the permission to pass through them. They failed where `/home` can't be listed.

## 0.1.100

- On Windows, `windows_folder` and `powershell_folder` name the folders of the system and of Windows PowerShell without the environment.

## 0.1.99

- Add moves that do not replace existing entries, and a directory flush for durable local restore operations.
- On Windows, send Ctrl-Break to an owned child started in a new console process group.

- On Windows, remove known directory trees relative to a retained handle. Directory enumeration and deletion use the opened handles and never descend through reparse points.

## 0.1.98

- Add `system_id::current()` to read the computer's own id without starting a program. Containers have no id for this purpose, nor has a Linux computer whose id systemd makes anew at each start, and the value is redacted in Debug output.
- Linux uses the D-Bus machine id only when `/etc/machine-id` is absent, not when it is unreadable or has no usable id.

## 0.1.97

- A test that failed on a busy computer. The library is the same as 0.1.96.

## 0.1.96

- Add `windows_on_arm()`: whether Windows runs on an Arm processor, also for a program built for x64 that only runs emulated there.
- `running_programs()` on Linux: a program that ends at that moment is left out. Before, a look in the middle of its end listed it without a path, as if it hid it.

## 0.1.95

- Linux: a module gets its own name back in `ps` and `top` when it takes its registration channel with `take_registration_channel()`. The service starts it through an open file, and Linux named it after the file's number. Modules that sign in without the channel call the new `process_name::restore()` at their start.

## 0.1.94

- `ProcessTable` finds the processes of a tree without going through the whole table for each one. With many running commands, a look at their memory and processor time takes less computing time.
- On Windows, add `windows_console::ignore_ctrl_c_and_break()`: a program can keep running after Ctrl-C or Ctrl-Break without changing how its children respond.

## 0.1.93

- Add `later_writes_change_ctime()`: whether every later write to a file will show in its change time, so that a result computed from its contents can be kept. On Linux it is false while another program has the file open or mapped for writing, and on file systems that aren't known to show such writes.

## 0.1.92

- On Windows, `windows_acl::verify_current_owner` accepts files that SYSTEM or Administrators own, as `verify_owner_only` does. A program that a person runs as administrator makes its files that way.
- On Windows, `spawn_detached` starts the program also when this process's job forbids leaving it. The program then stays in the job. It failed with "Access is denied".

## 0.1.91

- On macOS, `code_signature` and `SuspendedSignature` accept the program of an app. Its code directory has the hashes of the app's `Info.plist` and of its resources, which lie outside the program. Until now such a program counted as one with a broken signature.
- Add `person_session`: whether a process has a controlling terminal (`has_terminal`), on Linux its login session (`login_scope`), and on macOS the process that answers for it (`responsible_pid`).
- Add `local_peer::DiagnosticProcess::start_time()`, which together with the process number tells a process from a later one with the same number.
- On macOS, add `settle_before_forks()`: a program that calls it at its start no longer sees a process it starts from one of several threads crash before it runs.
- Add `macos_version()`: the version of the running macOS, such as `15.7.1`.

## 0.1.90

- On Windows, add `runs_on_visible_desktop()`: whether the program belongs to a session that shows windows. It is false for services and for logins over SSH.

## 0.1.89

- On Windows, add `HeldImage::open_with_any_names()` and `HeldImage::names()`: a program file with several names (hard links) can be held, and all its names compared with a folder. `HeldImage::open()` and `require_single_link()` still refuse such a file.
- On Windows, add `listed_start_time()`: the start time of a process from the system's list, also of one that may not be opened.

## 0.1.88

- Tests: a test's signed program on macOS keeps every connection it opened, so a
  test can hold several at once.

## 0.1.87

- On Linux, `LinuxSocketPeer::handle_unsupported()` and `local_peer::peer_handle_unsupported()` tell a kernel that has no `SO_PEERPIDFD` (before 6.5) from one that failed to answer it.
- On Linux, add `linux_app_child::kernel_can_launch()`: whether the kernel has every call that starting and tracking an app needs (Linux 5.9).
- On Windows, `running_programs()` leaves out a program that is just ending. Its path is gone by then, so it counted by its name alone, and an update of the app in another folder waited for it.

## 0.1.86

- On Linux, add `user_scope::manager_environment_command()`, which asks the person's service manager for its present environment, `login_session::has_x11_display()`, `local_peer::socket_peer()`, and `linux_app_child::EndWatch`, which tells how a started app ended without reaping it.

## 0.1.85

- On macOS, add `name_the_input_terminal()`: a program whose standard input is `/dev/tty` gets the terminal under its own name instead, because macOS can't wait for key presses on `/dev/tty`.
- On macOS, add `answer_for_itself()`: a program that was started in a terminal starts again in place under its own identity. Only then may it change an app of its own maker without a permission for the terminal.

## 0.1.84

- Add `glibc_version()`: the version of the GNU C library that the program runs with on Linux, such as `2.35`.

## 0.1.83

- Add `release_free_memory()`: on Linux it gives back the memory that a program has freed. Without it a module that once read the whole model list holds hundreds of megabytes for as long as it runs. It does nothing on other systems.
- Add `hold_readable_lock` and `is_readable_lock_held`: a lock that tells whether the program that writes a file still runs, while others read the file. The system lets go of it when that program ends, however it ends.
- Add `account_number()` and `account_slot()`: a starting place in a list of choices that all accounts on a computer share, such as loopback ports. The first account starts at the beginning, the second one a place further, so they don't meet even when only one is signed in.

## 0.1.82

- Add `keep_new_files_private()`, for programs that write only CortexKit's own files: on Unix, everything they create is closed to other accounts.
- On Linux, add `pinned_process`: the program at the other end of a Unix-domain socket or loopback connection, held by a kernel handle together with its start time, so that nobody can take its place through a reused process number. Programs of another account are never given out.

## 0.1.81

- Add `DiagnosticProcess::executable()`: the program file of the process that opened a local connection, while that process runs. It is for display and must not decide what a caller may do.

## 0.1.80

- Add `running_programs()`: every process with the file it runs, or with the names it goes by when the system hides that file. Ended processes that nobody collected don't count.
- Add `spawn_detached`: start a program that goes on when its starter ends with its whole session or job, holds none of its descriptors, and on macOS answers for itself in privacy questions.
- On Windows, add `roaming_app_data()`: the account's roaming application data folder, asked from Windows and not from the environment.
- On Linux, add `user_scope` to give a process a systemd scope of its own.

## 0.1.79

- Add `code_signature::file_signature_and_sha256` for macOS: one read of a program gives its signature and its whole-file SHA-256, computed with CommonCrypto, and the caller can stop it between blocks.

## 0.1.78

- Refusing a path because of a symlink no longer says that its last part is the symlink; it can be any folder in the path.
- Add `windows_long_path`, which gives a path the form that Win32 calls with the old length limit accept, without looking at the file system.

## 0.1.77

- On Windows, `PrivateExecutableCopy::is_image_of` confirms the started program with the kernel's own record of its image, using the held file rather than the reported path.
- On Windows, the `ExecutableCapture::bind` methods make the same check and fail if the child doesn't run the captured file. The caller still owns that child and must end it.
- Add `SpawnedImage::runs_file`, which checks a bound child against any held file. `Child::image_path` is documented as text for diagnostics only.

## 0.1.76

- Add `local_peer::check_app_bundle(path, requirement)` on macOS: the signature, runtime and nested-code checks a connected app gets, for a bundle on disk that isn't running.
- Add `socket_peer::running_programs()` on macOS: the program path of every process this account can read.

## 0.1.75

- On Windows, durable file replacement and moves to new names support ordinary paths beyond `MAX_PATH`, including when the write-through legacy move is used.

## 0.1.74

- On Windows, the error from `PendingApp::duplicate_to` says when it could not close a process handle it had already copied into the requesting process.

## 0.1.73

- Add `LaunchNoncePipeHandoff::serve_until(pid, deadline, on_unread)`: it serves the Windows launch nonce pipe until an absolute deadline. When service ends without a complete delivery while the child still runs and the delivery guard is held, it calls `on_unread` once, after closing the pipe. Delivery, child exit and dropping the guard never call it. `serve` is unchanged.

## 0.1.72

- On macOS, child spawns strip unnamed inherited descriptors and can explicitly keep launch slots. The privacy trampoline also excludes unnamed descriptors when replacing itself with a module.

## 0.1.71

- Add `child_spawn::spawn_piped_isolated` on macOS: start an absolute program in a fixed absolute directory with an empty environment, connected only by a new stdin pipe and a new stdout pipe, with stderr on `/dev/null`. The child inherits no other descriptor (`POSIX_SPAWN_CLOEXEC_DEFAULT`), and the pipes are created under the exclusive child-creation lock so no spawn through this crate inherits them. The returned `IsolatedChild` kills and reaps an unreaped child on drop.

## 0.1.70

- Serialize child spawns on macOS so concurrent helpers cannot inherit each other's stdio pipes. Linux spawns still share the fork lock.

## 0.1.69

- Add Windows suspended app creation with held-file identity checks, per-launch job containment, and restricted handle transfer to a recorded process. The retained executable is opened with execute access for the mapped-image comparison, and the requester gets only the extra process query right it needs to repeat that comparison.
- Refuse multiply linked Windows app executables, keep descendants in the pending job unless they ask to break away, and distinguish surviving protected apps from missing processes at startup.
- Open the retained executable with execute access for the Windows mapped-image comparison and give the requester only the additional process query right needed to repeat that comparison.

## 0.1.68

- Add `bundle_fingerprint::BundleFingerprint` (Linux and macOS): a bounded, symlink-safe hash of every entry's path, type, device, inode, size, mtime, ctime and link target in a directory tree, for detecting any change to an app bundle.
- On macOS, `CapturedPeer::check_sealed_app_reusing` and `check_dev_app_reusing` accept a caller's `SealVerdicts` store and reuse its static bundle-seal verdict while the bundle's fingerprint is unchanged. The running process is still validated on every call; a verdict is offered for keeping only when the bundle was unchanged across verification and for two seconds before it.

## 0.1.67

- Add scoped Unix process-table walks that distinguish individual PID lookups, descendant trees, and session-inclusive trees.

## 0.1.66

- Expose Windows retained-file identity, length, last-write time and change time for metadata-only change detection.

## 0.1.65

- On Linux, `DescriptorExecutable` lets callers launch the file they opened
  even if its path has since changed. `opened_process_executable_identity`
  identifies a running program by opening its `/proc/<pid>/exe` link.
- On Windows, `Environment::names` lists the names in a child process's
  environment after inheritance and overrides, without exposing their values.
- Document how to read a Windows executable capture before binding to the
  suspended child, and when binding releases the no-delete handle.

## 0.1.64

- Add a sealed-memfd launch handoff and keep Linux socket peer pidfd evidence separate from advisory process observations. On Windows, hold an immutable executable capture, copy it into a sealed private folder whose ancestors are held against renaming, spawn a desktop app suspended with protected DACLs and verified mitigation policies, read system locations from the system, and record a pipe opener's creation time at accept.

## 0.1.63

- Expose an advisory macOS peer bundle identifier without validating code. Use it to decide when code verification is needed, never as proof of identity.

## 0.1.62

- Build for `x86_64-unknown-linux-musl` again: on Linux, the retained-replace
  name suffix reads its random bytes with `getrandom`, because the libc crate
  declares `getentropy` for glibc but not for musl. Other Unix targets keep
  `getentropy`.

## 0.1.61

- Declare the `windows-sys` `Wdk_Foundation` feature the Windows file-replace
  code uses. Builds of `subc-os` without Tokio failed on Windows, because only
  Tokio's dependencies had been switching that feature on.

## 0.1.60

- Add `protect_current_thread` to restrict fresh handles to the calling thread
  on Windows. The helper is a no-op on other platforms.

## 0.1.59

- Add suspended Windows spawning with protected process and primary-thread
  DACLs, explicit stdio inheritance, and asynchronous exit waiting. A program
  path without an extension resolves as std's `Command` resolves it (the
  `.exe` sibling if present, else the file itself); other non-`.exe`
  extensions are refused.

## 0.1.58

- Verify macOS desktop bundle seals and bind them to captured process identity.
- Resolve a local caller's executable from its captured macOS audit token.
- Provide a dedicated trusted-build item in the daemon's data-protection
  keychain access group.

## 0.1.57

- Add a Windows directory creator that applies a protected, owner-only DACL
  to each missing directory without changing existing directories' ACLs.

## 0.1.56

- Expose the hard-link count from an already-open Windows file handle.
- Add a Windows test-support helper that restores Ctrl-C delivery in a test
  launcher whose parent marked Ctrl-C ignored.

## 0.1.55

- Expose a process-table birth baseline that uses boot-relative ticks on Linux,
  so birth ordering is unaffected by wall-clock steps.

## 0.1.54

- Expose the child-creation lock and direct Unix exec support. Restore
  descriptor flags before another spawn if exec fails; on Linux, exec the
  verified descriptor without resolving its path again.
- Adopt only the named inherited descriptor set at daemon resume, requiring the
  caller to uphold descriptor ownership. Expose the running macOS native
  CodeDirectory hash from Security.
- Enumerate complete process-group membership on Linux and macOS, returning
  errors rather than partial results. A process that exits while Linux is
  scanning `/proc` is skipped rather than failing the scan. On macOS, watch an owned, unreaped
  child's exit through a close-on-exec kqueue.

## 0.1.53

- Add retained-directory helpers that move a settings file aside, restore it with a no-replace rename, and prove a recovery folder writable with a probe file, on Unix and Windows.

## 0.1.52

- Add local-peer PID and live process-name diagnostics without changing what establishes peer trust.

## 0.1.51

- On Windows, verify that a placement file or directory is owned by the current
  user without following its final component or requiring a private access control list.

## 0.1.50

- Create owner-only directories exclusively without changing existing paths. On
  Windows, move running executables to unused names with write-through semantics
  and read or replace the current user's PATH registry value without expanding
  it or losing its type.
- Add a bounded TCP loopback connect on Windows that disables SYN retries
  when Winsock supports it, allowing prompt connection-refusal detection.

## 0.1.48

- Allow a caller to check the target's contents after flushing the staging file
  and immediately before each rename attempt. A failed check leaves the target intact.

## 0.1.47

- Preserve the root separator and other path components when opening canonical Windows paths. Open directories without requesting permission to list their contents, while still refusing reparse points in every component.

## 0.1.46

- On Windows, no-follow directory traversal shares writes so a directory open for writing does not block a scan. Traversal still checks each opened handle for reparse points and does not share delete access, keeping each checked directory pinned against rename or deletion while it is held. Regular file sharing is unchanged.

## 0.1.45

- Add handle-relative no-follow directory and singly linked file opens, distinguishing missing entries, symlinks or reparse points, nonregular files and hardlinks.

## 0.1.44

- Add retained-directory staging, metadata-preserving durable replacement, and
  exclusive publication of new files and directories on Linux, macOS and Windows.

## 0.1.43

- macOS: offer credentials-only Unix peer capture that retains the audit token
  for a later, separately scheduled code-signing check.

## 0.1.42

- Windows: atomically replace files held by delete-sharing readers using POSIX
  rename semantics, preserving retained identities and publication flushing.
  Unsupported volumes retain the atomic write-through move and its refusals.

## 0.1.41

- macOS: keep the configuration sealing key in the data protection keychain,
  restricted to the daemon's provisioned access group and available after the
  first unlock on this device only. Report a missing entitlement separately
  from denied access. The old login-keychain item is left in place and never
  read again.

## 0.1.40

- macOS: accept a registration channel whose inode the daemon read as zero while
  the child reads a real one, falling back to the socket-name and peer-PID checks
  as for a child-side zero. Seen on a macOS VM, where every module otherwise fell
  back to the launch nonce.

## 0.1.39

- Add all-component no-symlink directory opens and a retained-handle query for
  Windows legacy volume serial/file index identities, distinct from FILE_ID_INFO.

## 0.1.38

- Reserve Unix descriptor 6 for an identity-bearing script pipe and keep all
  descriptor placement sources above the reserved range.
- Add all-component no-symlink file opens and validated script-pipe readers.

## 0.1.37

- The config store's keychain backend accepts the designated requirement
  codesign writes for an Apple Development certificate (identifier, Apple
  anchor, leaf common name and the Worldwide Developer Relations intermediate
  marker), beside the Developer ID form bound to a team. Before, a daemon signed
  with an Apple Development certificate could not open the keychain, so its
  config store came up unverified and recovery held every module.

## 0.1.36

- On Windows, a process whose listed parent appears after it in the system
  process list is recorded with no live parent (the parent exited and its pid
  was reused). Windows never reparents, so before this a new process holding a
  reused pid inherited the old children: an unopenable one (csrss.exe and
  wininit.exe name an exited smss.exe) made every tree rooted at the new
  process unknown, and a readable one was linked to it as a child. The rule
  uses the list's creation order, not start times, which move when the clock
  steps.

## 0.1.35

- Add bounded, no-follow regular-file capture, retained file identities and
  durable replacement for approved configuration stores. Replacement errors say
  whether bytes may already have been published; callers must not keep treating
  the old approval as authoritative after such an error.
- Add sealing-key and anchor storage, with redacted, zeroizing key handling and
  a macOS keychain implementation for appropriately signed daemons. Test-only
  file-backed stores require both `test-support` and a development executable
  name; they are not a production keychain fallback.
- Add child-bound private registration channels and retained child-spawn
  witnesses. Windows pipes keep their first instance reserved across foreign
  disconnects and expose synchronous retirement. Module SDKs can adopt these
  APIs without exposing a launch nonce to unrelated local connections.
- Expose macOS process code-directory hashes and validated per-slice file hashes
  for checking approved executable content, including kernel validity and exec
  race checks. Preserve narrowed process-table reads and coverage checks for
  daemon resource accounting.
  These primitives do not enable configuration stamping: the gate ships with
  the stamp off, and unstamped installs behave as before.

## 0.1.34

- Add `ProcessTable::read_for`, a walk narrowed to an interest set of pids, and
  `ProcessTable::covers`. One listing supplies every process's parent and start
  (on macOS a single `sysctl(KERN_PROC_ALL)` instead of a pid list plus a
  parent query per process). The per-process identity, session, name, resource
  and final identity re-check reads (which drop processes that exited during
  the walk) then run only for the interest pids, every process in a
  session one of them leads, every process with an unknown session or parent,
  all their descendants, and every ancestor of those. For every covered pid
  the answers, including trees rooted at interest pids and their reported
  uncertainty, equal a full walk's. Windows still reads the full table.
- macOS walks compare each process's identity with the listing's start time,
  so a pid reused between the listing and its identity read is uncertainty
  rather than a new process paired with the old one's parent.
- `ProcessTable::read` keeps reading every process, now from the same single
  listing on macOS.

## 0.1.33

- Tests find the admission fixture with `cortexkit_test_support::cargo_profile_bin`,
  which also works in Cargo 1.100's test-executable layout. Test code only.

## 0.1.32

- Enumerate Windows process creation identities with their parent and program names, and compare them against retained process handles instead of the adjustable wall clock. Clock rollback can no longer silently drop live processes; PID reuse remains explicit uncertainty.

## 0.1.31

- Distinguish confirmed process exits from unreadable identities during Linux and macOS tree walks. Drop exited children instead of invalidating their parent's reading, without counting an exited child's CPU beside its parent's reaped counter. Unknown identities and PID reuse still reject the related tree.
- Cover live child churn with a bounded Linux/macOS integration test and preserve deterministic no-double-counting checks at both identity fences.
- Recognize Linux's `PF_EXITING` flag before the zombie state: memory can already be gone while the process still reports state `R`. Keep malformed flags and genuine read failures unknown rather than treating missing memory as zero.
- Treat an exiting procfs read's `ESRCH` (no such process) like a missing record only after an independent absence check; hidden live PIDs and permission failures remain unknown.

## 0.1.30

- Reject partial Toolhelp enumerations on Windows and failed Mach timebase reads on macOS instead of reporting successful but incorrect resources. Native macOS coverage verifies that an unreaped zombie is excluded without poisoning an unrelated tree.
- Read a protected macOS process's current parent through its validated sysctl record when BSD process info is denied, so unrelated protected processes do not make every module tree unavailable.
- Fence complete process walks against exits during resource reads, expose ordered walk revisions and separate identity uncertainty from confirmed exit. Structural tree ownership remains queryable when only a resource counter is unavailable.
- Keep own and reaped-child CPU from the same native snapshot separate for membership-aware accounting. Unreadable members and unresolved related identities invalidate a tree instead of silently producing a partial sum.

- Convert Linux process start times against the current boot-time value so clock steps do not split SDK and daemon identities. Windows snapshots now retain pinned process handles, and a pinned process can report its final CPU after exit.
- Add read-only process-tree CPU/memory snapshots with Unix reaped-child and session accounting, program groups, PID-reuse checks, and a shared Unix-epoch millisecond process start-time helper.

## 0.1.29

- Add a CLOEXEC pre-exec admission gate with bounded parent-side PID readiness,
  explicit one-shot release, and EOF cancellation before the image can run.
- Expose process-session identity and validated boot-UUID comparison so recovery
  cannot confuse recycled group numbers from another session or host boot.
- Read the exact birth of an owned unreaped macOS child, including a zombie,
  without changing ordinary process liveness checks.
- Add safe process-group identity, group-only query and PID-listing APIs for verified per-process recovery on Linux and macOS. macOS uses libc's proc_bsdinfo layout; an exiting process is reported as gone.
- Add a safe current-boot UUID reader backed by Linux boot_id or macOS kern.bootsessionuuid, with no fallback identity on read or validation errors.

## 0.1.28

- Add non-reaping Unix child-exit observation for container-lifetime decisions.
  An already-reaped child returns an error instead of being treated as a valid
  process-group anchor.

## 0.1.27

- Add Windows `profile_dir()`: the profile folder Windows records for the
  account that owns the current process. It takes the user SID from the
  process token and reads that SID's `ProfileImagePath` under
  `HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList`
  without expanding it, so no environment variable can change the result.
  A failed lookup returns an `io::Error`, and an empty, non-absolute,
  `%`-containing or embedded-NUL value returns `InvalidData`. It doesn't check
  that the folder exists. Local AppData's known folder can't serve this
  purpose: measured on Windows, a process started with a different
  `USERPROFILE` resolves it under that value.

## 0.1.26

- Patch release of the operating-system helper alongside the coordinated route-identity release. No operating-system behavior changes.

## 0.1.25

- The operator-app resolver missed macOS daemons writing to the production home-directory runtime location because it only knew the Darwin temporary directory. Add safe Unix `real_user_home_dir()` using `getpwuid_r(getuid())`, never `HOME`, so clients can include that location without reading environment variables. Password entries are read with a growable buffer and missing or non-absolute home directories return an error. Add `effective_uid()` for owner-based candidate selection; all FFI remains inside subc-os.

## 0.1.24

- Add the safe macOS-only `darwin_user_temp_dir()` API. It reads `confstr(_CS_DARWIN_USER_TEMP_DIR)`, validates the complete, terminated absolute path, and never consults `TMPDIR` or any other environment variable. The platform FFI stays inside subc-os so callers can keep forbidding unsafe code.

## 0.1.23

- Add `local_peer::capture_unix_peer` and `CapturedPeer::check_code_requirement`. macOS keeps the accept-time audit token private and uses it for `SecCodeCheckValidity`, requires hardened runtime, and returns the optional short version from the validated code's signing information. The result distinguishes satisfied, not satisfied and unverifiable; missing tokens and non-macOS platforms are unverifiable. No pid or executable path can stand in for a captured token. Existing advisory observation APIs are unchanged.
- Do not construct an owned Core Foundation reference for a null Create/Copy result: dropping that reference called `CFRelease(NULL)` and trapped instead of returning an unverifiable result.

## 0.1.22

- Add `named_pipe`, the Windows side of the daemon's local listener. `owner_only_security` builds a protected DACL that grants full access to the current user's SID, plus LocalSystem and Administrators, which Win32 lets into a kernel object whatever its DACL says; no other user is admitted. `create_end(name, first)` creates one end through tokio's overlapped named-pipe server with that DACL (`create_with_security_attributes_raw`, the one unsafe call tokio cannot wrap), `PIPE_REJECT_REMOTE_CLIENTS` and unlimited instances; `first` sets `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a name another process already holds fails the bind instead of being shared. `reject_remote_client` and `reject_remote_client_raw` refuse a client that reached the pipe from another machine, as a second gate behind the kernel's. `current_user_sid_string` returns the current user's SID in `S-1-5-21-…` form. Other platforms report `Unsupported`.

## 0.1.21

- Add `local_peer`, which describes the process at the other end of an accepted local-endpoint connection from kernel primitives read on that connection. `observe_unix_peer` takes an accepted Unix-domain socket: on macOS it reads the `LOCAL_PEERTOKEN` audit token (effective uid and pid) and the guest code the token names (its path, and its signing identifier only when `SecCodeCheckValidity` with no requirement passes); on Linux it reads `SO_PEERPIDFD` and `SO_PEERCRED`, reads `/proc/<pid>/exe` and keeps it only if the pidfd still reports the peer alive after the read, and reports the peer unobserved when the kernel lacks `SO_PEERPIDFD`. `observe_pipe_client` takes a connected Windows named-pipe server instance: a local client's pid from `GetNamedPipeClientProcessId`, then, through a `PROCESS_QUERY_LIMITED_INFORMATION` handle, its token user SID and `QueryFullProcessImageNameW` path; a client on another machine is unobserved. A failed uid or SID read makes the peer unobserved; a failed executable or signing-identifier read leaves out only that value. With `test-support`, `observe_unix_peer_forcing` and `observe_pipe_client_forcing` force each read failure. Observations describe the peer and authorize nothing. On macOS the Core Foundation and Security frameworks are loaded on the first observation rather than linked, so programs that link this crate but never observe a peer don't load them (Core Foundation's start-up adds `__CF_USER_TEXT_ENCODING` to the process environment).

## 0.1.20

- Add `parent_pid(pid)`: the parent process id the kernel reports, on macOS,
  Linux and Windows, or `None` when it can't be read (another user's process,
  a zombie, or an exited process). On Windows a parent id that now names a
  process created after the child is rejected as reused.

## 0.1.19

- Run Unix launch-nonce descriptor-sensitive tests in separate processes so parallel tests opening files, sockets or pidfds cannot change their descriptor-number assumptions. Require the child to report the exact passing test and a one-test success summary, since a filter matching no tests also exits successfully. Production handoff behavior is unchanged.
- Check cross-process resource usage against a child's retained, touched private memory rather than assuming a sleeping executable uses less memory than the test process. Require the caller's usage to stay below the child's lower bound, so a regression that reads the caller's usage for the child fails the test.

## 0.1.18

- Add the `host` module: total and available memory (`host::memory`), the 1, 5 and 15 minute load averages (`host::load_average`, `None` on Windows) and the total and free space of the filesystem holding a path (`host::disk_space`), for macOS, Linux and Windows. Each returns `None` when the value can't be read, never zeros.

## 0.1.17

- Add `socket_peer::loopback_socket_peer`, a best-effort lookup of the connecting process's PID and executable for an accepted loopback TCP connection. Match the peer's full socket tuple using libproc on macOS, socket inodes in Linux procfs, and the Windows extended TCP owner table. Unavailable or unreadable identities return `None`; this information is for caller descriptions, not authentication.
- Return `None` when macOS libproc or Linux procfs finds multiple processes holding the peer socket, including an inherited descriptor between fork and exec. Duplicated descriptors in one process remain unambiguous. Windows' TCP owner table reports one owner per connection and cannot enumerate every process holding an inherited or duplicated socket handle; its best-effort description is unchanged.

## 0.1.16

- Add `windows_acl::restrict_current_process`, callable on every platform (a no-op outside Windows). On Windows, apply one protected process DACL granting only limited query, synchronization and termination rights to the token user and OWNER RIGHTS; the latter removes the owner's implicit ability to rewrite the DACL. This is startup defense in depth, not protection against administrators, `SeDebugPrivilege`, existing handles or memory already exposed.
- Add Windows cross-process tests for the retained daemon rights, denied memory/thread/handle/DACL access, and an unrestricted memory-read control.
- Read back and independently verify the restricted child's protected process DACL. Run access checks through a separate opener with `SeDebugPrivilege` removed, and report token elevation and privilege state to distinguish DACL failures from privileged bypasses on elevated Windows runners.

## 0.1.15

- Add `Process::observe_with_executable_access` and `ExecutableAccess` to distinguish Linux executable permission denial (EACCES/EPERM) from other failures. Preserve `Observation`, `FileIdentity`, and `Process::observe` for existing callers; macOS and Windows keep their previous observations. A non-dumpable Linux child can hide its executable while its start time remains readable.
- Add `Process::is_alive_but_unobservable` for Linux procfs mounts that hide the entire process entry. Keep a PID-backed handle when pidfds are unavailable but signal-zero still finds the process; missing procfs evidence is not proof of exit.

## 0.1.14

- Add PID-authenticated one-time Windows launch-nonce pipes and the cached `pipe` source. Reserve a protected, non-inheritable first instance before spawn, reject remote clients, and keep wrong-PID clients from receiving bytes. The current-user DACL grants read, synchronize and the write-attributes bit required by libuv, never generic write or pipe-instance creation.
- Call `FlushFileBuffers` before disconnecting and closing the server, and record delivery only after the connected module process has read all buffered nonce bytes. Cancel a stalled flush when that spawned process exits, the caller drops the delivery guard, or the serving deadline expires; the daemon currently supplies a one-second registration deadline. Wait for completion only for overlapped operations actually submitted to Windows, and obtain byte counts through `GetOverlappedResult` even when a call completes immediately.
- Allow a failed or incomplete pipe read to use `SUBC_LAUNCH_NONCE` only when `SUBC_LAUNCH_NONCE_PIPE_FALLBACK=env` explicitly permits it. The daemon offers the same secret through both sources until every module reads the pipe: matching complete reads cache `pipe`, while reads using the permitted copy cache `env`. Without that permission, pipe errors remain errors; Unix descriptor reads never use an environment copy after a descriptor is named. Windows tests allocate directories through `cortexkit_test_support::ScratchDir`, which owns their cleanup.

## 0.1.13

- Normalize and resolve Windows ACL helper paths before converting them to extended-length drive or UNC paths. Private file and directory creation and path-based ACL checks now support paths beyond `MAX_PATH`, including relative inputs, while preserving already-verbatim paths.

## 0.1.12

- Add Windows handle-pinned creation-time checks, explicit forced stop and exit waiting, and working-set/CPU readings. Capture executable volume and full 128-bit file ID under a no-delete handle before suspended spawn; bind to the returned child handle and report unavailable after exit or unconfirmed observations. File-object agreement does not verify content.

## 0.1.11

- Add Windows protected owner-only DACL primitives: private file and directory creation, narrowing of existing directories and their inherited descendants, and opened-handle owner/DACL verification. Reparse-point directories and foreign owners are refused; credential readers never repair insecure files.

## 0.1.10

- Add `process_identity` with opaque, versioned kernel start times and PID-reuse-safe `Alive`/`Dead`/`Unknown` liveness checks. Encodings match existing Linux and macOS lease identities; Linux zombies count as dead, and unreadable or incompatible identities remain unknown. Callers must treat unknown as alive and reclaim leases or scratch directories only on dead. Other Unix platforms can probe existence; Windows returns unknown.

## 0.1.9

- Make the resource-usage test retain touched private memory instead of assuming mapped executable pages contribute at least a megabyte to physical footprint. This avoids false failures in fresh macOS test processes while still checking memory units and kind. Production resource readings are unchanged.

## 0.1.8

- Add a macOS `test-support` helper that waits for an owned child's exit without reaping it, so supervisor tests can deterministically exercise their already-exited `try_wait` arm. No production behaviour changes.

## 0.1.7

- Add `privacy_identity::DisclaimedCommand`, so a module can launch its own child processes (agent shells, sandboxed workers) as their own macOS privacy identity instead of inheriting the module's grants. The caller's binary acts as a launcher: its `main` calls `trampoline_main` first, and the builder re-executes it, which then replaces itself with the child as a new responsible process, the same way the daemon launches modules. `probe` checks the launcher once at startup. `ExecConfirmation::confirm` waits, up to a caller deadline, for proof that the child really started; a named refusal, a timeout or a malformed answer is an error, never success. On other platforms the program starts directly and confirmation succeeds at once. Supports arguments, environment, working directory, stdio, and a Tokio command behind the `tokio` feature. After spawning, drop the command before confirming: it holds the parent's end of the confirmation pipe.

## 0.1.6

- Add a shared macOS launch trampoline that gives each supervised process its own privacy identity (it disclaims responsibility and replaces itself with the module through `POSIX_SPAWN_SETEXEC`), startup capability probe and independent exec-acknowledgement pipe. Missing private API or spawn errors fail closed with named exit codes; pid, group, stdio and fd-3 nonce survive. Test-only responsibility observations and fault injection are gated by the `test-support` feature and separate fixture entry point.
- Add a test-only, allocation-free pre-exec pause for proving how fork temporarily retains close-on-exec descriptors. The shipped privacy trampoline is unchanged.
