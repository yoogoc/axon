//! Exercise the public main! entry from a separate ELF, not an in-process mock.
use crate::plugin_process::{Package, deadline};
use axon_abi::{Handle, Status};
use axon_axi::{Message, message::Bytes};
use axon_plugin::lifecycle::wire::*;
use axon_rt::{axi::Slot, executor::Runtime};

fn generation(
    parent: Handle,
    package: &Package<'_>,
    runtime: &mut Runtime,
    generation: u64,
) -> Result<(), Status> {
    let process = package.launch_instance(parent, |_| None)?;
    let reactor = runtime.reactor();
    let slot = process.instance_slot()?;
    let client = InstanceClient {
        slot: Slot::new(reactor.clone(), slot),
    };
    let result = runtime
        .block_on(reactor.timeout(
            async {
                let config = Bytes(generation.encode().map_err(|_| Status::INVALID_ARGS)?);
                let update = || {
                    client.reconfigure(ReconfigureRequest {
                        config: config.clone(),
                    })
                };
                if client.health(HealthRequest {}).await != Ok(Health::Starting)
                    || update().await != Ok(Err(LifecycleError::InvalidState))
                    || client
                        .apply(ApplyRequest {
                            config: config.clone(),
                        })
                        .await
                        != Ok(Ok(()))
                    || update().await != Ok(Err(LifecycleError::Unsupported))
                    || client
                        .reconfigure(ReconfigureRequest {
                            config: Bytes(alloc::vec![0]),
                        })
                        .await
                        != Ok(Err(LifecycleError::InvalidConfig))
                    || client.health(HealthRequest {}).await != Ok(Health::Healthy)
                    || client
                        .dispose(DisposeRequest {
                            deadline_ns: deadline()?.0,
                        })
                        .await
                        != Ok(Ok(()))
                    || update().await != Ok(Err(LifecycleError::InvalidState))
                    || !matches!(
                        client.health(HealthRequest {}).await,
                        Ok(Health::Failed { .. })
                    )
                {
                    return Err(Status::BAD_STATE);
                }
                Ok(())
            },
            deadline()?,
        ))?
        .flatten();
    drop(client);
    process.dispose_unbound()?;
    result
}

pub(crate) fn run(parent: Handle, fs: &axon_boot::BootFs<'_>) -> Result<(), Status> {
    let package = Package::load(fs, "demo-instance")?;
    let manifest = &package.manifest;
    if manifest.plugin != "demo-instance"
        || !manifest.config.0.is_empty()
        || manifest.restart != axon_realmd::manager::wire::RestartPolicy::Never
    {
        return Err(Status::INVALID_ARGS);
    }
    axon_rt::println!("realmd: loaded AXI Manifest for {}", manifest.name);
    let mut runtime = Runtime::new(parent)?;
    if fs.get("hello-service.manifest").is_some() {
        let before = super::scope_info(parent)?;
        config_rollback(parent, fs, &mut runtime)?;
        if settled_scope(parent, &mut runtime, before)? != before {
            return Err(Status::BAD_STATE);
        }
    }
    if fs.get("lifecycle-probe.manifest").is_some() {
        injection(parent, fs)?;
        if fs.get("telemetry-provider.manifest").is_some() {
            publication(parent, fs, &mut runtime)?;
            if fs.get("stats-probe.manifest").is_some() {
                let before = super::scope_info(parent)?;
                dependency_recovery(parent, fs, &mut runtime)?;
                if settled_scope(parent, &mut runtime, before)? != before {
                    return Err(Status::BAD_STATE);
                }
                axon_rt::println!(
                    "realmd: required consumer resumed on original Slot, optional consumer unchanged, Scope unchanged"
                );
            }
            supervision(parent, fs, &mut runtime)?;
        }
        rollback(parent, fs, &mut runtime)?;
    }
    generation(parent, &package, &mut runtime, 1)?;
    let baseline = super::scope_info(parent)?;
    for id in 2..=4 {
        generation(parent, &package, &mut runtime, id)?;
    }
    let after = super::scope_info(parent)?;
    if after != baseline {
        for info in [baseline, after] {
            axon_rt::println!(
                "plugin Scope: children={} quota={} effects={} pending={} used={:?}",
                info.children,
                info.quota_children,
                info.effects,
                info.pending_charges,
                info.used
            );
            axon_rt::println!("delegated={:?}", info.delegated);
        }
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!("axon-plugin: main! launched 4 isolated generations, Scope unchanged");
    Ok(())
}

fn injection(parent: Handle, fs: &axon_boot::BootFs<'_>) -> Result<(), Status> {
    use axon_realmd::manager::wire::Operation;
    use axon_rt::executor::Endpoint;
    use axon_sys::OwnedHandle;
    let mut runtime = Runtime::new(parent)?;
    let protocol = axon_axi::protocol_id("example", "Telemetry", 1);
    let (slot, endpoint) = unsafe {
        let slot = OwnedHandle::from_raw(axon_sys::slot_create(parent, 81, protocol)?);
        let endpoint =
            OwnedHandle::from_raw(axon_sys::endpoint_create(parent, protocol as u32 as u64)?);
        axon_sys::slot_rebind(slot.as_handle(), endpoint.as_handle())?;
        (slot, endpoint)
    };
    let reactor = runtime.reactor();
    let calls = alloc::rc::Rc::new(core::cell::Cell::new(0));
    let observed = calls.clone();
    let _server = runtime.spawn_local(async move {
        let observed = observed.as_ref();
        Endpoint::new(&reactor, &endpoint, 1)?
            .serve(|request| async move {
                if request.header.protocol != protocol as u32
                    || request.header.method != 0
                    || !request.handles.is_empty()
                {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
                let value = u64::decode(&request.payload).map_err(|_| Status::INVALID_ARGS)?;
                observed.set(observed.get() + 1);
                (value + 1).encode().map_err(|_| Status::BAD_STATE)
            })
            .await
    })?;
    let mut manifest = Package::load(fs, "lifecycle-probe")?.manifest;
    manifest.config = Bytes(43u8.encode().map_err(|_| Status::INVALID_ARGS)?);
    let mut group = crate::process_group::Group::apply(
        parent,
        fs,
        alloc::vec![Operation::Add { manifest }],
        &mut runtime,
        |key| (key == "telemetry").then_some(&slot),
    )?;
    let endpoint = group
        .instance_endpoint("lifecycle-probe")
        .ok_or(Status::NOT_FOUND)?;
    fault(endpoint, PROTOCOL_ID as u32)?;
    let expires = deadline()?;
    group.poll_until(parent, &mut runtime, &mut alloc::vec::Vec::new(), expires)?;
    while calls.get() == 1 {
        if unsafe { axon_sys::clock_get()? } >= expires {
            return Err(Status::TIMED_OUT);
        }
        runtime.block_on(runtime.reactor().sleep(1_000_000))??;
        group.poll(parent, &mut runtime, &mut alloc::vec::Vec::new())?;
    }
    if calls.get() != 2 || group.instance_endpoint("lifecycle-probe").is_none() {
        return Err(Status::BAD_STATE);
    }
    group.stop(&mut runtime)?;
    axon_rt::println!(
        "realmd: restricted process import called telemetry, undeclared fs absent after restart"
    );
    Ok(())
}

fn publication(
    parent: Handle,
    fs: &axon_boot::BootFs<'_>,
    runtime: &mut Runtime,
) -> Result<(), Status> {
    use axon_realmd::manager::wire::Operation;
    let provider = Package::load(fs, "telemetry-provider")?.manifest;
    let mut client = Package::load(fs, "lifecycle-probe")?.manifest;
    client.config = Bytes(43u8.encode().map_err(|_| Status::INVALID_ARGS)?);
    let operations = alloc::vec![
        Operation::Add { manifest: client },
        Operation::Add { manifest: provider },
    ];
    for _ in 0..3 {
        let before = super::scope_info(parent)?;
        let mut group =
            crate::process_group::Group::apply(parent, fs, operations.clone(), runtime, |_| None)?;
        let slot = group.slot("telemetry").ok_or(Status::NOT_FOUND)?;
        if axon_rt::axi::protocol_id(slot)? != axon_axi::protocol_id("example", "Telemetry", 1) {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        use axon_axi::rpc::Slot as _;
        let protocol = axon_rt::axi::protocol_id(slot)? as u32;
        let reactor = runtime.reactor();
        let retained = Slot::new(
            reactor.clone(),
            slot.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT)?,
        );
        let stats = group.slot("telemetry.stats").ok_or(Status::NOT_FOUND)?;
        let stats_protocol = axon_axi::protocol_id("example", "Statistics", 1) as u32;
        let observer = Slot::new(
            reactor.clone(),
            stats.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT)?,
        );
        let total = |runtime: &mut Runtime| {
            runtime
                .block_on(reactor.timeout(observer.call(stats_protocol, 0, &[]), deadline()?))??
        };
        if total(runtime)? != 1u64.to_le_bytes() {
            return Err(Status::BAD_STATE);
        }
        let consumer = group
            .instance_endpoint("lifecycle-probe")
            .ok_or(Status::NOT_FOUND)?;
        let previous = group
            .provider_endpoint("telemetry")
            .ok_or(Status::NOT_FOUND)?;
        let writer = Slot::new(
            reactor.clone(),
            slot.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT)?,
        )
        .wait_for_admission();
        let writes = runtime.spawn_local(async move {
            for value in 0..32u64 {
                let reply = writer.call(protocol, 0, &value.to_le_bytes()).await?;
                if reply != (value + 1).to_le_bytes() {
                    return Err(Status::PROTOCOL_MISMATCH);
                }
            }
            Ok::<(), Status>(())
        })?;
        let generation = group.replace(
            "telemetry-provider",
            false,
            parent,
            runtime,
            &mut alloc::vec::Vec::new(),
        )?;
        runtime
            .block_on(reactor.timeout(writes, deadline()?))??
            .flatten()?;
        let calls = runtime
            .block_on(reactor.timeout(retained.call(protocol, 1, &[]), deadline()?))???;
        if calls != 33u64.to_le_bytes() {
            return Err(Status::BAD_STATE);
        }
        let reply = runtime.block_on(reactor.timeout(
            retained.call(protocol, 0, &41u64.to_le_bytes()),
            deadline()?,
        ))???;
        if generation != 2
            || reply != 42u64.to_le_bytes()
            || total(runtime)? != 34u64.to_le_bytes()
            || group.instance_endpoint("lifecycle-probe") != Some(consumer)
            || group.provider_endpoint("telemetry") == Some(previous)
        {
            return Err(Status::BAD_STATE);
        }
        let replacement = [axon_realmd::patch::ProcessEdit::Replace(
            "telemetry-provider".into(),
            "telemetry-provider".into(),
            Some(alloc::vec::Vec::new()),
        )];
        let current = group
            .provider_endpoint("telemetry")
            .ok_or(Status::NOT_FOUND)?;
        let mut events = alloc::vec::Vec::new();
        if group.commit_batch(&replacement, parent, runtime, &mut events, |_| {
            Err(Status::CANCELED)
        }) != Err(Status::CANCELED)
            || !events.is_empty()
            || group.provider_endpoint("telemetry") != Some(current)
            || total(runtime)? != 34u64.to_le_bytes()
        {
            return Err(Status::BAD_STATE);
        }
        group.commit_batch(&replacement, parent, runtime, &mut events, |_| Ok(()))?;
        if group.provider_endpoint("telemetry") == Some(current)
            || group.instance_endpoint("lifecycle-probe") != Some(consumer)
            || total(runtime)? != 34u64.to_le_bytes()
            || !matches!(events.as_slice(), [axon_realmd::events::system::Notification::ServiceRebound(first), axon_realmd::events::system::Notification::ServiceRebound(second), axon_realmd::events::system::Notification::StateChanged(_)] if first.generation == 3 && second.generation == 3)
        {
            return Err(Status::BAD_STATE);
        }
        drop(retained);
        drop(observer);
        group.stop(runtime)?;
        let after = settled_scope(parent, runtime, before)?;
        if group.slot("telemetry").is_some() || after != before {
            for info in [before, after] {
                axon_rt::println!(
                    "publication: children={} effects={} pending={} used={:?} delegated={:?}",
                    info.children,
                    info.effects,
                    info.pending_charges,
                    info.used,
                    info.delegated
                );
            }
            return Err(Status::BAD_STATE);
        }
    }
    axon_rt::println!("realmd: 96 concurrent increments across 3 handoffs, Scope unchanged");
    axon_rt::println!(
        "realmd: AP4 Replace preserved VMO state and consumer on rollback and commit"
    );
    Ok(())
}

fn fault(endpoint: Handle, protocol: u32) -> Result<(), Status> {
    use axon_abi::{Instant, MsgHeader, ipc::RegisterMessage, syscall::number};
    let header = MsgHeader {
        protocol,
        method: u16::MAX,
        flags: MsgHeader::ONEWAY,
        ..Default::default()
    };
    axon_sys::ipc_registers(
        number::IPC_SEND,
        endpoint,
        RegisterMessage::new(header, &[])?,
        Instant(0),
    )?;
    Ok(())
}

fn settled_scope(
    parent: Handle,
    runtime: &mut Runtime,
    before: axon_abi::scope_info::ScopeInfo,
) -> Result<axon_abi::scope_info::ScopeInfo, Status> {
    let expires = deadline()?;
    loop {
        let after = super::scope_info(parent)?;
        if after == before || unsafe { axon_sys::clock_get()? } >= expires {
            return Ok(after);
        }
        runtime.block_on(runtime.reactor().sleep(1_000_000))??;
    }
}

fn dependency_recovery(
    parent: Handle,
    fs: &axon_boot::BootFs<'_>,
    runtime: &mut Runtime,
) -> Result<(), Status> {
    use axon_abi::{Instant, Rights};
    use axon_axi::rpc::Slot as _;
    use axon_realmd::{
        RestartStatus,
        events::system::{InstanceState, Notification},
        manager::wire::Operation,
    };
    let provider = Package::load(fs, "telemetry-provider")?.manifest;
    let mut optional = Package::load(fs, "lifecycle-probe")?.manifest;
    optional.config = Bytes(43u8.encode().map_err(|_| Status::INVALID_ARGS)?);
    let required = Package::load(fs, "stats-probe")?.manifest;
    let operations: alloc::vec::Vec<_> = [optional, required, provider]
        .into_iter()
        .map(|manifest| Operation::Add { manifest })
        .collect();
    let mut layers = axon_realmd::patch::PatchLayers::default();
    layers
        .set_membership("telemetry-provider", false)
        .map_err(|_| Status::BAD_STATE)?
        .commit();
    let mut recovered = crate::process_group::Group::apply_layers(
        parent,
        fs,
        operations.clone(),
        runtime,
        |_| None,
        &layers,
    )?;
    let retained = recovered
        .instance_endpoint("lifecycle-probe")
        .ok_or(Status::BAD_STATE)?;
    let mut startup = recovered.startup_events();
    if recovered.slot("telemetry").is_some()
        || recovered.slot_state("stats.snapshot") != "pending"
        || !startup.iter().any(|event| matches!(event, Notification::StateChanged(state) if state.instance.name == "stats-probe" && state.instance.state == InstanceState::Pending))
    {
        return Err(Status::BAD_STATE);
    }
    recovered.membership("telemetry-provider", true, parent, runtime, &mut startup)?;
    if recovered.slot_state("stats.snapshot") != "healthy"
        || recovered.instance_endpoint("lifecycle-probe") != Some(retained)
    {
        return Err(Status::BAD_STATE);
    }
    recovered.stop(runtime)?;
    axon_rt::println!(
        "realmd: AP3 replay held required consumer pending and preserved optional consumer"
    );
    let mut group = crate::process_group::Group::apply(parent, fs, operations, runtime, |_| None)?;
    let optional = group
        .instance_endpoint("lifecycle-probe")
        .ok_or(Status::NOT_FOUND)?;
    let grant = group
        .slot("stats.snapshot")
        .ok_or(Status::NOT_FOUND)?
        .restrict(Rights::WRITE | Rights::INSPECT)?;
    let protocol = axon_rt::axi::protocol_id(&grant)? as u32;
    let reactor = runtime.reactor();
    let client = Slot::new(reactor.clone(), grant);
    let snapshot = |runtime: &mut Runtime| {
        runtime.block_on(reactor.timeout(client.call(protocol, 0, &[]), deadline()?))??
    };
    if snapshot(runtime)? != 1u64.to_le_bytes() {
        return Err(Status::BAD_STATE);
    }
    let mut events = alloc::vec::Vec::new();
    fault(
        group
            .provider_endpoint("telemetry")
            .ok_or(Status::NOT_FOUND)?,
        axon_axi::protocol_id("example", "Telemetry", 1) as u32,
    )?;
    group.poll_until(parent, runtime, &mut events, deadline()?)?;
    if group.slot_state("stats.snapshot") != "pending"
        || snapshot(runtime) != Err(Status::SHOULD_WAIT)
        || group.instance_endpoint("lifecycle-probe") != Some(optional)
        || !matches!(events.last(), Some(Notification::StateChanged(state)) if state.instance.name == "stats-probe" && state.instance.state == InstanceState::Pending)
    {
        return Err(Status::BAD_STATE);
    }
    let Some(RestartStatus::Waiting { deadline }) = group.supervision("telemetry") else {
        return Err(Status::BAD_STATE);
    };
    runtime.block_on(reactor.sleep_until(Instant(deadline * 1_000_000)))??;
    events.clear();
    group.poll(parent, runtime, &mut events)?;
    if snapshot(runtime)? != 0u64.to_le_bytes()
        || group.instance_endpoint("lifecycle-probe") != Some(optional)
        || !group
            .process_states()
            .any(|state| state == ("stats-probe", "healthy", 2, 0))
        || !matches!(events.last(), Some(Notification::StateChanged(state)) if state.instance.name == "stats-probe" && state.instance.state == InstanceState::Active)
    {
        return Err(Status::BAD_STATE);
    }
    events.clear();
    if group.commit_membership(
        "telemetry-provider",
        false,
        parent,
        runtime,
        &mut events,
        Some(|_: &mut Runtime| Err(Status::BAD_STATE)),
    ) != Err(Status::BAD_STATE)
        || !events.is_empty()
        || snapshot(runtime).is_err()
    {
        return Err(Status::BAD_STATE);
    }
    group.membership("telemetry-provider", false, parent, runtime, &mut events)?;
    group.poll(parent, runtime, &mut events)?;
    if group.slot("telemetry").is_some()
        || group.slot_state("stats.snapshot") != "pending"
        || snapshot(runtime) != Err(Status::SHOULD_WAIT)
        || group.instance_endpoint("lifecycle-probe") != Some(optional)
        || !matches!(events.first(), Some(Notification::StateChanged(state)) if state.instance.name == "stats-probe" && state.instance.state == InstanceState::Pending)
        || !matches!(events.last(), Some(Notification::StateChanged(state)) if state.instance.name == "telemetry-provider" && state.instance.state == InstanceState::Disposed)
    {
        return Err(Status::BAD_STATE);
    }
    events.clear();
    if group.commit_membership(
        "telemetry-provider",
        true,
        parent,
        runtime,
        &mut events,
        Some(|_: &mut Runtime| Err(Status::BAD_STATE)),
    ) != Err(Status::BAD_STATE)
        || !events.is_empty()
        || group.slot("telemetry").is_some()
        || snapshot(runtime) != Err(Status::SHOULD_WAIT)
    {
        return Err(Status::BAD_STATE);
    }
    group.membership("telemetry-provider", true, parent, runtime, &mut events)?;
    if snapshot(runtime)? != 0u64.to_le_bytes()
        || group.instance_endpoint("lifecycle-probe") != Some(optional)
        || !group
            .process_states()
            .any(|state| state == ("stats-probe", "healthy", 3, 0))
        || !matches!(events.first(), Some(Notification::ServiceAdded(added)) if added.key == "telemetry" && added.generation == 3)
    {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!("realmd: explicit removal cascaded, original client recovered after add");
    let membership = |present| {
        [
            axon_realmd::patch::ProcessEdit::Membership("stats-probe".into(), present),
            axon_realmd::patch::ProcessEdit::Membership("telemetry-provider".into(), present),
        ]
    };
    events.clear();
    group.commit_batch(&membership(false), parent, runtime, &mut events, |_| Ok(()))?;
    if group.slot("telemetry").is_some()
        || group.slot("stats.snapshot").is_some()
        || snapshot(runtime) != Err(Status::SHOULD_WAIT)
        || !matches!(events.first(), Some(Notification::ServiceRemoved(item)) if item.key == "stats.snapshot")
    {
        return Err(Status::BAD_STATE);
    }
    events.clear();
    if group.commit_batch(&membership(true), parent, runtime, &mut events, |_| {
        Err(Status::CANCELED)
    }) != Err(Status::CANCELED)
        || !events.is_empty()
        || group.slot("telemetry").is_some()
        || snapshot(runtime) != Err(Status::SHOULD_WAIT)
    {
        return Err(Status::BAD_STATE);
    }
    group.commit_batch(&membership(true), parent, runtime, &mut events, |_| Ok(()))?;
    if snapshot(runtime)? != 0u64.to_le_bytes()
        || group.instance_endpoint("lifecycle-probe") != Some(optional)
        || !matches!(events.last(), Some(Notification::StateChanged(state)) if state.instance.name == "stats-probe" && state.instance.state == InstanceState::Active)
    {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!(
        "realmd: AP4 removed consumers first, rejected staged add, restored original client"
    );
    drop(client);
    group.stop(runtime)
}

fn supervision(
    parent: Handle,
    fs: &axon_boot::BootFs<'_>,
    runtime: &mut Runtime,
) -> Result<(), Status> {
    let before = super::scope_info(parent)?;
    restart_provider(parent, fs, runtime)?;
    if settled_scope(parent, runtime, before)? != before {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!("realmd: telemetry Slot rebound 3 times, circuit open, Scope unchanged");
    Ok(())
}

fn restart_provider(
    parent: Handle,
    fs: &axon_boot::BootFs<'_>,
    runtime: &mut Runtime,
) -> Result<(), Status> {
    use axon_abi::{Instant, Rights};
    use axon_axi::rpc::Slot as _;
    use axon_realmd::{RestartStatus, manager::wire::Operation};
    let manifest = Package::load(fs, "telemetry-provider")?.manifest;
    let mut group = crate::process_group::Group::apply(
        parent,
        fs,
        alloc::vec![Operation::Add { manifest }],
        runtime,
        |_| None,
    )?;
    let grant = group
        .slot("telemetry")
        .ok_or(Status::NOT_FOUND)?
        .restrict(Rights::WRITE | Rights::INSPECT)?;
    let protocol = axon_rt::axi::protocol_id(&grant)? as u32;
    let reactor = runtime.reactor();
    let client = Slot::new(reactor.clone(), grant);
    let call = |runtime: &mut Runtime| {
        runtime.block_on(
            reactor.timeout(client.call(protocol, 0, &41u64.to_le_bytes()), deadline()?),
        )??
    };
    use axon_realmd::events::system::{InstanceState, Notification};
    let id = group.instances().next().ok_or(Status::NOT_FOUND)?.0;
    let mut events = alloc::vec::Vec::new();
    for attempt in 0..=3 {
        if group.slot_state("telemetry") != "healthy" || call(runtime)? != 42u64.to_le_bytes() {
            return Err(Status::PROTOCOL_MISMATCH);
        }
        fault(
            group
                .provider_endpoint("telemetry")
                .ok_or(Status::NOT_FOUND)?,
            protocol,
        )?;
        group.poll_until(parent, runtime, &mut events, deadline()?)?;
        if !matches!(events.as_slice(), [Notification::StateChanged(change)]
            if change.instance.id == id && change.instance.state == InstanceState::Failed
            && change.generation == attempt + 1)
        {
            return Err(Status::BAD_STATE);
        }
        events.clear();
        let expected = if attempt < 3 {
            "waiting"
        } else {
            "circuit-open"
        };
        if group.slot_state("telemetry") != expected || call(runtime) != Err(Status::SHOULD_WAIT) {
            return Err(Status::BAD_STATE);
        }
        match group.supervision("telemetry") {
            Some(RestartStatus::Waiting { deadline }) if attempt < 3 => {
                runtime.block_on(reactor.sleep_until(Instant(deadline * 1_000_000)))??;
                group.poll(parent, runtime, &mut events)?;
                if !matches!(events.as_slice(), [Notification::ServiceRebound(binding), Notification::ServiceRebound(stats), Notification::StateChanged(change)]
                    if binding.key == "telemetry" && binding.instance == id && binding.generation == attempt + 2
                    && stats.key == "telemetry.stats" && stats.instance == id && stats.generation == binding.generation
                    && change.instance.id == id && change.instance.state == InstanceState::Active
                    && change.generation == binding.generation)
                {
                    return Err(Status::BAD_STATE);
                }
                events.clear();
            }
            Some(RestartStatus::CircuitOpen) if attempt == 3 => (),
            _ => return Err(Status::BAD_STATE),
        }
    }
    drop(client);
    group.stop(runtime)
}

fn config_rollback(
    parent: Handle,
    fs: &axon_boot::BootFs<'_>,
    runtime: &mut Runtime,
) -> Result<(), Status> {
    use axon_axi::rpc::Slot as _;
    use axon_realmd::manager::wire::Operation;
    let mut manifest = Package::load(fs, "hello-service")?.manifest;
    manifest.config = Bytes(0u64.to_le_bytes().to_vec());
    let telemetry = Package::load(fs, "telemetry-provider")?.manifest;
    let counter = Package::load(fs, "hello-counter")?.manifest;
    let audit = Package::load(fs, "hello-audit")?.manifest;
    let mut group = crate::process_group::Group::apply(
        parent,
        fs,
        alloc::vec![
            Operation::Add { manifest },
            Operation::Add {
                manifest: telemetry
            },
            Operation::Add { manifest: counter },
            Operation::Add { manifest: audit }
        ],
        runtime,
        |_| None,
    )?;
    let endpoint = group.provider_endpoint("hello").ok_or(Status::NOT_FOUND)?;
    let slot = group.slot("hello").ok_or(Status::NOT_FOUND)?;
    let protocol = axon_rt::axi::protocol_id(slot)? as u32;
    let reactor = runtime.reactor();
    let client = Slot::new(
        reactor.clone(),
        slot.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT)?,
    );
    let mut events = alloc::vec::Vec::new();
    let failed = group.configure(
        "hello-service",
        Some(&1u64.to_le_bytes()),
        parent,
        runtime,
        &mut events,
        |_| Err(Status::CANCELED),
    );
    let payload = alloc::string::String::from("Axon")
        .encode()
        .map_err(|_| Status::INVALID_ARGS)?;
    let reply =
        runtime.block_on(reactor.timeout(client.call(protocol, 0, &payload), deadline()?))???;
    if failed != Err(Status::CANCELED)
        || !events.is_empty()
        || group.provider_endpoint("hello") != Some(endpoint)
        || group.process_states().next() != Some(("hello-service", "healthy", 1, 0))
        || alloc::string::String::decode(&reply).as_deref() != Ok("Hello, Axon!")
    {
        return Err(Status::BAD_STATE);
    }
    for (config, expected) in [
        (Some(1u64.to_le_bytes()), "Welcome, Axon!"),
        (None, "Hello, Axon!"),
    ] {
        group.configure(
            "hello-service",
            config.as_ref().map(|bytes| bytes.as_slice()),
            parent,
            runtime,
            &mut events,
            |_| Ok(()),
        )?;
        let reply = runtime
            .block_on(reactor.timeout(client.call(protocol, 0, &payload), deadline()?))???;
        if !events.is_empty()
            || group.provider_endpoint("hello") != Some(endpoint)
            || group.process_states().next() != Some(("hello-service", "healthy", 1, 0))
            || alloc::string::String::decode(&reply).as_deref() != Ok(expected)
        {
            return Err(Status::BAD_STATE);
        }
    }
    use axon_realmd::patch::ProcessEdit;
    let provider = group
        .provider_endpoint("telemetry")
        .ok_or(Status::NOT_FOUND)?;
    let edits = [
        ProcessEdit::Config("hello-service".into(), Some(1u64.to_le_bytes().to_vec())),
        ProcessEdit::Membership("telemetry-provider".into(), false),
    ];
    let failed = group.commit_batch(&edits, parent, runtime, &mut events, |_| {
        Err(Status::CANCELED)
    });
    let reply =
        runtime.block_on(reactor.timeout(client.call(protocol, 0, &payload), deadline()?))???;
    if failed != Err(Status::CANCELED)
        || !events.is_empty()
        || group.provider_endpoint("telemetry") != Some(provider)
        || group.provider_endpoint("hello") != Some(endpoint)
        || alloc::string::String::decode(&reply).as_deref() != Ok("Hello, Axon!")
    {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!(
        "realmd: hot config and AP4 persistence failure restored original processes and Slots"
    );
    let name = "hello-counter";
    let greet = |runtime: &mut Runtime| {
        runtime.block_on(reactor.timeout(client.call(protocol, 0, &payload), deadline()?))??
    };
    if group.set_interceptor(name, "hello", true, runtime, &mut events, |_| {
        Err(Status::CANCELED)
    }) != Err(Status::CANCELED)
        || !events.is_empty()
        || group.interceptor_count(name) != Err(Status::NOT_FOUND)
        || greet(runtime).is_err()
    {
        return Err(Status::BAD_STATE);
    }
    group.set_interceptor(name, "hello", true, runtime, &mut events, |_| Ok(()))?;
    events.clear();
    if group.set_interceptor(name, "hello", false, runtime, &mut events, |_| {
        Err(Status::CANCELED)
    }) != Err(Status::CANCELED)
        || !events.is_empty()
        || greet(runtime).is_err()
        || group.interceptor_count(name)? != 1
    {
        return Err(Status::BAD_STATE);
    }
    let (child, protocol) = group.interceptor_endpoint(name)?;
    fault(child, protocol)?;
    let expires = deadline()?;
    while !group
        .process_states()
        .any(|state| state == (name, "attached", 2, 1))
    {
        if unsafe { axon_sys::clock_get()? } >= expires {
            return Err(Status::TIMED_OUT);
        }
        runtime.block_on(reactor.sleep(1_000_000))??;
        group.poll(parent, runtime, &mut events)?;
    }
    if greet(runtime).is_err()
        || group.interceptor_count(name)? != 1
        || group.provider_endpoint("hello") != Some(endpoint)
    {
        return Err(Status::BAD_STATE);
    }
    group.set_interceptor(name, "hello", false, runtime, &mut events, |_| Ok(()))?;
    greet(runtime)?;
    let mixed = |enabled| {
        [
            ProcessEdit::Intercept(name.into(), "hello".into(), enabled),
            ProcessEdit::Config(
                "hello-service".into(),
                Some(u64::from(enabled).to_le_bytes().to_vec()),
            ),
        ]
    };
    for enabled in [true, false] {
        events.clear();
        let edits = mixed(enabled);
        if group.commit_batch(&edits, parent, runtime, &mut events, |_| {
            Err(Status::CANCELED)
        }) != Err(Status::CANCELED)
            || !events.is_empty()
            || alloc::string::String::decode(&greet(runtime)?).as_deref()
                != Ok(if enabled {
                    "Hello, Axon!"
                } else {
                    "Welcome, Axon!"
                })
            || group.interceptor_count(name)
                != if enabled {
                    Err(Status::NOT_FOUND)
                } else {
                    Ok(2)
                }
        {
            return Err(Status::BAD_STATE);
        }
        group.commit_batch(&edits, parent, runtime, &mut events, |_| Ok(()))?;
        if events.len() != 1
            || group.provider_endpoint("hello") != Some(endpoint)
            || alloc::string::String::decode(&greet(runtime)?).as_deref()
                != Ok(if enabled {
                    "Welcome, Axon!"
                } else {
                    "Hello, Axon!"
                })
            || group.interceptor_count(name)
                != if enabled {
                    Ok(1)
                } else {
                    Err(Status::NOT_FOUND)
                }
        {
            return Err(Status::BAD_STATE);
        }
    }
    axon_rt::println!(
        "realmd: mixed interceptor and Set commit and rollback preserved live client"
    );
    group.set_interceptor("hello-audit", "hello", true, runtime, &mut events, |_| {
        Ok(())
    })?;
    greet(runtime)?;
    group.set_interceptor(name, "hello", true, runtime, &mut events, |_| Ok(()))?;
    greet(runtime)?;
    let first = runtime
        .block_on(reactor.timeout(client.call(protocol, u16::MAX, &[]), deadline()?))???;
    if first != 1u64.to_le_bytes() || group.interceptor_count("hello-audit:hello")? != 2 {
        return Err(Status::BAD_STATE);
    }
    group.set_interceptor(name, "hello", false, runtime, &mut events, |_| Ok(()))?;
    let next = runtime
        .block_on(reactor.timeout(client.call(protocol, u16::MAX, &[]), deadline()?))???;
    if next != 2u64.to_le_bytes() {
        return Err(Status::BAD_STATE);
    }
    axon_rt::println!(
        "realmd: reverse attachment retained declared interceptor order and promoted next hop on detach"
    );
    let audit =
        |key: &str, enabled| ProcessEdit::Intercept("hello-audit".into(), key.into(), enabled);
    let switch = [audit("hello", false), audit("telemetry.stats", true)];
    group.commit_batch(&switch, parent, runtime, &mut events, |_| Ok(()))?;
    let stats = group.slot("telemetry.stats").ok_or(Status::NOT_FOUND)?;
    let stats_protocol = axon_rt::axi::protocol_id(stats)? as u32;
    let stats = Slot::new(
        reactor.clone(),
        stats.restrict(axon_abi::Rights::WRITE | axon_abi::Rights::INSPECT)?,
    );
    let total = |runtime: &mut Runtime| {
        runtime.block_on(reactor.timeout(stats.call(stats_protocol, 0, &[]), deadline()?))??
    };
    total(runtime)?;
    if group.interceptor_count("hello-audit:hello") != Err(Status::NOT_FOUND)
        || group.interceptor_count("hello-audit:telemetry.stats")? != 1
    {
        return Err(Status::BAD_STATE);
    }
    group.set_interceptor("hello-audit", "hello", true, runtime, &mut events, |_| {
        Ok(())
    })?;
    greet(runtime)?;
    total(runtime)?;
    if group.interceptor_count("hello-audit:hello")? != 1
        || group.interceptor_count("hello-audit:telemetry.stats")? != 2
    {
        return Err(Status::BAD_STATE);
    }
    drop(stats);
    axon_rt::println!(
        "realmd: multi-target interceptor switched bindings and counted independent protocols"
    );
    drop(client);
    group.stop(runtime)?;
    axon_rt::println!(
        "realmd: AP5 attach and detach rollback, interceptor crash recovery and retained client passed"
    );
    Ok(())
}

fn rollback(
    parent: Handle,
    fs: &axon_boot::BootFs<'_>,
    runtime: &mut Runtime,
) -> Result<(), Status> {
    use axon_realmd::manager::wire::Operation;
    let mut first = Package::load(fs, "demo-instance")?.manifest;
    first.config = Bytes(1u64.encode().map_err(|_| Status::INVALID_ARGS)?);
    let mut second = Package::load(fs, "lifecycle-probe")?.manifest;
    second.config = Bytes(0u8.encode().map_err(|_| Status::INVALID_ARGS)?);
    let operations = alloc::vec![
        Operation::Add { manifest: first },
        Operation::Add { manifest: second },
    ];
    for _ in 0..3 {
        let before = super::scope_info(parent)?;
        let result =
            crate::process_group::Group::apply(parent, fs, operations.clone(), runtime, |_| None);
        let after = super::scope_info(parent)?;
        if !matches!(result, Err(Status::INVALID_ARGS)) || after != before {
            axon_rt::println!(
                "rollback: {:?}, before={:?} after={:?} children={} pending={}",
                result.err(),
                before.used,
                after.used,
                after.children,
                after.pending_charges
            );
            return Err(Status::BAD_STATE);
        }
    }
    axon_rt::println!("realmd: 3 failed process group launches rolled back, Scope unchanged");
    Ok(())
}
