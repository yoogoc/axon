//! Only ash can submit a patch. Its single service loop gates admission to
//! fs and net until both the new configuration and journal are committed.
use crate::{
    counter::Counter,
    disk::JournalDisk,
    network::Nic,
    services::{Host, Services},
};
use alloc::vec::Vec;
use axon_abi::{MsgHeader, Status};
use axon_axi::Message;
use axon_journald::volume::{Error as Io, Record, Volume};
use axon_netd::stack::Stack;
use axon_realmd::{
    Realm, RealmId,
    builtin::{FS_COUNTER, Overrides, schema},
    events::durable::{DISK_ROOT, DURABLE_EVENT, decode_event},
    manager::{
        Manager, PatchCommand,
        wire::{self, Operation, RealmError},
    },
    patch::{APPLY, PATCH_LEN, PatchFile, REVERT},
    patch::{Error as PatchError, PatchLayers},
};
use core::fmt::{self, Write};

impl Services {
    pub fn replay_patches(
        &mut self,
        startup: axon_realmd::builtin::Overrides,
    ) -> Result<(), Status> {
        // Disk recovery already validated and folded every committed record.
        // Do not launch superseded providers or run historical side effects.
        let view = startup.resolve(self.patches.effective());
        self.startup = startup;
        if view.net.is_some() {
            self.replace_net()?;
        }
        if view.fs_counter {
            self.counter.set(true).map_err(|_| Status::BAD_STATE)?;
        }
        Ok(())
    }

    pub fn manager_request(
        &mut self,
        header: MsgHeader,
        body: &[u8],
        approval: Approval,
    ) -> Result<Vec<u8>, Status> {
        let revoke = |id| self.broker.close_realm(id);
        let scope = self.scope_info()?.koid.as_raw();
        let mut changes = Changes {
            processes: &mut self.processes,
            events: &mut self.process_events,
            scope,
            owner: self.scope,
            runtime: &mut self.runtime,
            patches: &mut self.patches,
            startup: self.startup,
            network: &mut self.network,
            counter: &mut self.counter,
            journal: &self.journal,
        };
        let mut commit = |tree: &mut Realm<Host>, command| {
            let apply = !matches!(command, PatchCommand::Revert(_));
            let before = tree.get("net");
            let id = changes.commit(tree, command, &approval)?;
            self.committed = Some((apply.then_some(id), tree.get("net") != before));
            Ok(id)
        };
        let manager = Manager::new(&mut self.realm, RealmId::ROOT, &revoke);
        let manager = match approval {
            Approval::Denied => manager,
            Approval::Dispose(id) => manager.approve_disposal_once(id),
            Approval::Runtime | Approval::File(_) => manager.approve_once(&mut commit),
        };
        // Manager methods are synchronous. Reserve the Port driver exclusively
        // for the private Journal RPC inside the approved commit callback.
        axon_rt::executor::Executor::new()
            .drive(
                wire::dispatch(&manager, header.protocol, header.method, body),
                |_| Err(Status::BAD_STATE),
            )?
            .map_err(|_| Status::PROTOCOL_MISMATCH)
    }

    fn submit_patch(
        &mut self,
        method: &str,
        request: impl Message,
        approval: Approval,
    ) -> Result<Vec<u8>, &'static str> {
        let ordinal = wire::SCHEMA
            .methods
            .iter()
            .position(|m| m.name == method)
            .ok_or("unknown method")?;
        let payload = request
            .encode_with_handles(0)
            .map_err(|_| "invalid patch")?;
        self.exchange("realm", ordinal, &payload, |host, header, body| {
            host.manager_request(header, body, approval)
        })
        .map_err(|_| "manager unavailable")
    }

    fn update(&mut self, args: &str) -> Result<u64, &'static str> {
        if let Some(path) = args.strip_prefix("apply ") {
            let mut bytes = [0; PATCH_LEN + 1];
            let len = self
                .files
                .read_root_file(path.trim(), 0, &mut bytes)
                .map_err(|_| "cannot read patch")?;
            let file = PatchFile::decode(&bytes[..len]).map_err(|_| "invalid patch")?;
            let mut operations = Vec::new();
            if file.replace_net {
                operations.push(Operation::Replace {
                    instance: self
                        .realm
                        .declaration_id(RealmId::ROOT, "net")
                        .ok_or("net unavailable")?,
                    manifest: schema("net").unwrap().manifest(),
                });
            }
            if let Some(on) = file.fs_counter {
                let key = "fs".into();
                operations.push(if on {
                    Operation::Intercept {
                        key,
                        instance: FS_COUNTER,
                    }
                } else {
                    Operation::Unintercept {
                        key,
                        instance: FS_COUNTER,
                    }
                });
            }
            let request = wire::ApplyPatchRequest {
                realm: 0,
                patch: wire::Patch {
                    layer: "runtime".into(),
                    operations,
                },
            };
            let reply = self.submit_patch("apply_patch", request, Approval::File(file.id))?;
            wire::ApplyPatchResponse::decode(&reply)
                .map_err(|_| "bad manager reply")?
                .map_err(|e| match e {
                    RealmError::AlreadyExists => "already applied",
                    RealmError::InvalidPatch => "invalid patch",
                    _ => "apply failed",
                })
        } else if let Some(id) = args.strip_prefix("revert ") {
            let patch_id = id.trim().parse().map_err(|_| "invalid id")?;
            let request = wire::RevertPatchRequest { realm: 0, patch_id };
            let reply = self.submit_patch("revert_patch", request, Approval::Runtime)?;
            wire::RevertPatchResponse::decode(&reply)
                .map_err(|_| "bad manager reply")?
                .map_err(|e| match e {
                    RealmError::NotFound => "not active",
                    RealmError::InvalidPatch => "invalid id",
                    _ => "revert failed",
                })?;
            Ok(patch_id)
        } else {
            Err("usage: patch apply <file> | patch revert <id> | patch ls")
        }
    }
}

// Only the local file adapter can supply an explicit legacy AP1 ID. It is
// never derived from the untrusted AXI layer name or operation fields.
pub enum Approval {
    Denied,
    Runtime,
    File(u64),
    Dispose(u64),
}

struct Changes<'a> {
    processes: &'a mut crate::process_group::Group<'static>,
    events: &'a mut Vec<axon_realmd::events::system::Notification>,
    scope: u64,
    owner: axon_abi::Handle,
    runtime: &'a mut axon_rt::executor::Runtime,
    patches: &'a mut PatchLayers,
    startup: Overrides,
    network: &'a mut Option<Stack<Nic>>,
    counter: &'a mut Counter,
    journal: &'a core::cell::RefCell<Volume<JournalDisk>>,
}

impl Changes<'_> {
    fn commit(
        &mut self,
        realm: &mut Realm<Host>,
        command: PatchCommand,
        approval: &Approval,
    ) -> Result<u64, RealmError> {
        let old = self.startup.resolve(self.patches.effective());
        let change = match command {
            PatchCommand::InterceptProcess {
                instance,
                key,
                enabled,
            } => {
                if !matches!(approval, Approval::Runtime) {
                    return Err(RealmError::PermissionDenied);
                }
                let name = self
                    .processes
                    .interceptor_name(instance, &key)
                    .ok_or(RealmError::InvalidPatch)?;
                self.patches
                    .intercept(name, &key, enabled)
                    .map_err(|_| RealmError::InvalidPatch)?
            }
            PatchCommand::ProcessBatch(operations) => {
                use axon_realmd::patch::ProcessEdit;
                if !matches!(approval, Approval::Runtime) {
                    return Err(RealmError::PermissionDenied);
                }
                let mut edits = Vec::with_capacity(operations.len());
                for operation in operations {
                    let enabled = matches!(operation, Operation::Intercept { .. });
                    let name = |id| {
                        self.processes
                            .process_name(id)
                            .map(alloc::string::String::from)
                            .ok_or(RealmError::NotFound)
                    };
                    edits.push(match operation {
                        Operation::Intercept { instance, key }
                        | Operation::Unintercept { instance, key } => {
                            let package = self
                                .processes
                                .interceptor_name(instance, &key)
                                .ok_or(RealmError::InvalidPatch)?;
                            ProcessEdit::Intercept(package.into(), key, enabled)
                        }
                        Operation::Replace {
                            instance,
                            mut manifest,
                        } => {
                            let target = name(instance)?;
                            let config = core::mem::take(&mut manifest.config.0);
                            self.processes
                                .validate_replacement(&target, &manifest)
                                .map_err(|_| RealmError::InvalidPatch)?;
                            ProcessEdit::Replace(target, manifest.name, Some(config))
                        }
                        Operation::Add { manifest } => {
                            self.processes
                                .validate_add(&manifest)
                                .map_err(|_| RealmError::InvalidPatch)?;
                            ProcessEdit::Membership(manifest.name, true)
                        }
                        Operation::Remove { instance } => {
                            ProcessEdit::Membership(name(instance)?, false)
                        }
                        Operation::Set { instance, config } => {
                            ProcessEdit::Config(name(instance)?, Some(config.0))
                        }
                    });
                }
                self.patches
                    .batch(edits)
                    .map_err(|_| RealmError::InvalidPatch)?
            }
            PatchCommand::AddProcess(manifest) => {
                if !matches!(approval, Approval::Runtime) {
                    return Err(RealmError::PermissionDenied);
                }
                self.processes
                    .validate_add(&manifest)
                    .map_err(|error| match error {
                        Status::NOT_FOUND => RealmError::NotFound,
                        Status::ALREADY_EXISTS => RealmError::AlreadyExists,
                        _ => RealmError::InvalidPatch,
                    })?;
                self.patches
                    .set_membership(&manifest.name, true)
                    .map_err(|_| RealmError::InvalidPatch)?
            }
            PatchCommand::RemoveProcess(instance) => {
                if !matches!(approval, Approval::Runtime) {
                    return Err(RealmError::PermissionDenied);
                }
                let name = self
                    .processes
                    .process_name(instance)
                    .ok_or(RealmError::NotFound)?;
                self.patches
                    .set_membership(name, false)
                    .map_err(|_| RealmError::InvalidPatch)?
            }
            PatchCommand::SetProcess { instance, config } => {
                if !matches!(approval, Approval::Runtime) {
                    return Err(RealmError::PermissionDenied);
                }
                let name = self
                    .processes
                    .process_name(instance)
                    .ok_or(RealmError::NotFound)?;
                self.patches
                    .set_process(name, &config.0)
                    .map_err(|_| RealmError::InvalidPatch)?
            }
            PatchCommand::Apply(ops) => {
                let id = match approval {
                    Approval::File(id) => *id,
                    Approval::Runtime => self.patches.next_id().map_err(|_| RealmError::Busy)?,
                    Approval::Denied | Approval::Dispose(_) => {
                        return Err(RealmError::PermissionDenied);
                    }
                };
                let file = PatchFile {
                    id,
                    replace_net: ops.replace_net,
                    fs_counter: ops.fs_counter,
                };
                self.patches
                    .apply(&file.encode().map_err(|_| RealmError::InvalidPatch)?)
                    .map_err(|e| match e {
                        PatchError::Duplicate => RealmError::AlreadyExists,
                        PatchError::Full => RealmError::Busy,
                        _ => RealmError::InvalidPatch,
                    })?
            }
            PatchCommand::Revert(id) => {
                self.patches.revert(id).map_err(|_| RealmError::NotFound)?
            }
        };
        let next = self.startup.resolve(change.next());
        let id = change.id();
        let replacement = if next.net != old.net {
            Some(
                self.network
                    .as_ref()
                    .ok_or(RealmError::NotFound)?
                    .prepare_replacement(),
            )
        } else {
            None
        };
        // Keep both publications behind the same admission gate. On failure
        // restore network routes before retiring the staged interceptor.
        let persist_with = |runtime: &mut axon_rt::executor::Runtime| {
            let writer = axon_realmd::journal::PatchWriter::new(
                self.journal,
                self.scope,
                || {
                    // SAFETY: no pointer arguments.
                    unsafe { axon_sys::clock_get() }
                        .map(|time| time.0)
                        .map_err(|_| axon_realmd::journal::wire::JournalError::Io)
                },
                &change,
            );
            crate::durable::persist_patch(self.owner, runtime, &writer)
        };
        if let Some((name, key, enabled)) = change.interception_target() {
            self.processes
                .set_interceptor(name, key, enabled, self.runtime, self.events, |runtime| {
                    persist_with(runtime).map_err(|_| Status::BAD_STATE)
                })
                .map_err(|error| match error {
                    Status::NOT_FOUND => RealmError::NotFound,
                    Status::INVALID_ARGS | Status::NOT_SUPPORTED => RealmError::InvalidPatch,
                    _ => RealmError::Busy,
                })?;
            change.commit();
            return Ok(id);
        }
        if let Some(targets) = change.batch_targets() {
            self.processes
                .commit_batch(&targets, self.owner, self.runtime, self.events, |runtime| {
                    persist_with(runtime).map_err(|_| Status::BAD_STATE)
                })
                .map_err(|error| match error {
                    Status::NOT_FOUND => RealmError::NotFound,
                    Status::INVALID_ARGS | Status::NOT_SUPPORTED => RealmError::InvalidPatch,
                    _ => RealmError::Busy,
                })?;
            change.commit();
            return Ok(id);
        }
        if let Some((name, present)) = change.membership_target() {
            let mut persisted = false;
            let result = self.processes.commit_membership(
                name,
                present,
                self.owner,
                self.runtime,
                self.events,
                Some(|runtime: &mut axon_rt::executor::Runtime| {
                    persist_with(runtime).map_err(|_| Status::BAD_STATE)?;
                    persisted = true;
                    Ok(())
                }),
            );
            if persisted {
                change.commit();
                if let Err(error) = result {
                    axon_rt::println!(
                        "realmd: membership patch {id} committed, cleanup failed: {error:?}"
                    );
                }
                return Ok(id);
            }
            return Err(match result {
                Err(Status::NOT_FOUND) => RealmError::NotFound,
                Err(Status::NOT_SUPPORTED | Status::INVALID_ARGS) => RealmError::InvalidPatch,
                _ => RealmError::Busy,
            });
        }
        if let Some((name, config)) = change.process_target() {
            self.processes
                .configure(
                    name,
                    config,
                    self.owner,
                    self.runtime,
                    self.events,
                    |runtime| persist_with(runtime).map_err(|_| Status::BAD_STATE),
                )
                .map_err(|error| match error {
                    Status::NOT_FOUND => RealmError::NotFound,
                    Status::INVALID_ARGS | Status::NOT_SUPPORTED => RealmError::InvalidPatch,
                    _ => RealmError::Busy,
                })?;
            change.commit();
            return Ok(id);
        }
        let mut persist = || persist_with(self.runtime);
        let commit = || {
            if replacement.is_some() {
                realm.replace_group_in(RealmId::ROOT, axon_realmd::builtin::NETD, persist)
            } else {
                persist()
            }
        };
        let outcome = if next.fs_counter && !self.counter.active() {
            self.counter.attach_transactional(commit)
        } else {
            commit()
        };
        if let Err(error) = outcome {
            axon_rt::println!("realmd: patch commit failed: {error:?}");
            return Err(RealmError::Busy);
        }
        if let Some(socket) = replacement {
            self.network.as_mut().unwrap().commit_replacement(socket);
        }
        if !next.fs_counter {
            self.counter.set(false).expect("detach interceptor");
        }
        change.commit();
        Ok(id)
    }
}

impl Services {
    pub fn patch(&mut self, args: &str) -> fmt::Result {
        if args == "ls" {
            self.console.write_str("active=[")?;
            for (i, id) in self.patches.ids().enumerate() {
                if i != 0 {
                    self.console.write_char(',')?;
                }
                write!(self.console, "{id}")?;
            }
            let runtime = self.patches.effective();
            let view = self.startup.resolve(runtime);
            write!(self.console, "] fs_counter={} net=", view.fs_counter)?;
            if self.startup.replace_net {
                self.console.write_str("startup")?;
            } else {
                write!(self.console, "{:?}", runtime.net)?;
            }
            if let Some(on) = self.startup.fs_counter {
                write!(self.console, " startup.fs_counter={on}")?;
            }
            return self.console.write_str("\r\n");
        }
        match self.update(args) {
            Ok(id) => write!(self.console, "patch committed id={id}\r\n"),
            Err(reason) => write!(self.console, "patch: {reason}\r\n"),
        }
    }

    pub fn show_journal(&mut self, args: &str) -> fmt::Result {
        let out = &mut self.console;
        let show = |seq, record: Record<'_>| {
            let op = match record.kind {
                axon_realmd::journal::LOG => {
                    let log = axon_realmd::journal::decode_log(record)?;
                    return write!(
                        out,
                        "seq={seq} log {:?} {}: {:?} {:?} time={} realm={} scope={}\r\n",
                        log.level,
                        log.target,
                        log.message,
                        log.fields,
                        record.time,
                        record.realm,
                        record.scope
                    )
                    .map_err(|_| Io::Io);
                }
                DURABLE_EVENT => {
                    let event = decode_event(record)?;
                    return write!(
                        out,
                        "seq={seq} event name={} bytes={} time={} realm={} scope={}\r\n",
                        event.name,
                        event.payload.0.len(),
                        record.time,
                        record.realm,
                        record.scope
                    )
                    .map_err(|_| Io::Io);
                }
                APPLY if record.realm == DISK_ROOT => "apply",
                REVERT if record.realm == DISK_ROOT => "revert",
                _ => return Err(Io::Corrupt),
            };
            let id = axon_realmd::patch::record_id(record.payload).map_err(|_| Io::Corrupt)?;
            write!(
                out,
                "seq={seq} {op} id={} time={} realm={} scope={}\r\n",
                id, record.time, record.realm, record.scope
            )
            .map_err(|_| Io::Io)
        };
        let mut journal = self.journal.borrow_mut();
        if let Some(value) = args.strip_prefix("retention ") {
            let value = value.trim();
            let records = if value == "off" {
                None
            } else {
                Some(value.parse::<u64>().map_err(|_| fmt::Error)?)
            };
            journal.set_retention(records).map_err(|_| fmt::Error)?;
            return write!(
                out,
                "journal retention={:?} floor={}\r\n",
                journal.retention(),
                journal.first_visible()
            );
        }
        let result = match args {
            "tail" => journal.tail(16, show),
            "query apply" => journal.query(0, 32, Some(APPLY), show),
            "query revert" => journal.query(0, 32, Some(REVERT), show),
            "query event" => journal.query(0, 32, Some(DURABLE_EVENT), show),
            "query log" => journal.query(0, 32, Some(axon_realmd::journal::LOG), show),
            _ => {
                return out
                    .write_str("usage: journal tail | journal query apply|revert|event|log | journal retention <count|off>\r\n");
            }
        };
        if let Err(e) = result {
            write!(out, "journal: {e:?}\r\n")?;
        }
        Ok(())
    }
}
