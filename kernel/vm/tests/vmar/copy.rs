use super::*;
use axon_hal::user_access::UserPtr;

impl PageTableCopy<Data> for Tables {
    fn check_copy_entry() -> Result<(), UserCopyError> {
        Ok(())
    }
    fn copy_from_owned<'a>(
        &mut self,
        output: &mut [u8],
        source: UserPtr<u8>,
        resolve: impl FnMut(u64) -> Option<&'a Data>,
    ) -> Result<(), UserCopyError> {
        self.copy_bytes(source, output.len(), false, resolve, |i, frame, offset| {
            frame.read(offset, &mut output[i..i + 1]).unwrap();
        })
    }
    fn copy_to_owned<'a>(
        &mut self,
        destination: UserPtr<u8>,
        input: &[u8],
        resolve: impl FnMut(u64) -> Option<&'a Data>,
    ) -> Result<(), UserCopyError> {
        self.copy_bytes(
            destination,
            input.len(),
            true,
            resolve,
            |i, frame, offset| {
                frame.write(offset, &input[i..i + 1]).unwrap();
            },
        )
    }
}
impl Tables {
    fn copy_bytes<'a>(
        &self,
        pointer: UserPtr<u8>,
        len: usize,
        write: bool,
        mut resolve: impl FnMut(u64) -> Option<&'a Data>,
        mut transfer: impl FnMut(usize, &Data, usize),
    ) -> Result<(), UserCopyError> {
        let range = pointer
            .slice(len)
            .byte_range(Self::user_range())
            .map_err(|_| UserCopyError::InvalidAddress)?;
        for (&va, &(pa, _)) in &self.leaves {
            if resolve(va).is_none_or(|frame| frame.address() != pa) {
                return Err(UserCopyError::Context(UserRunError::InvalidBacking));
            }
        }
        Pause::stop(&self.stats.copy_pause);
        for (i, address) in range.enumerate() {
            let (_, flags) = self
                .translate(address)
                .ok_or(UserCopyError::InvalidAddress)?;
            if !flags.user || (write && !flags.writable) {
                return Err(UserCopyError::InvalidAddress);
            }
            let frame =
                resolve(address).ok_or(UserCopyError::Context(UserRunError::InvalidBacking))?;
            transfer(i, frame, (address % 4096) as usize);
        }
        Ok(())
    }
}

#[test]
fn user_copy_resolves_nested_pins_permissions_prefixes_and_closed_roots() {
    let (backend, owner, source) = fixture();
    let space = root(&owner, &source);
    let child = space
        .allocate(&owner, Placement::At(0), 8192, no_entropy)
        .unwrap();
    let vmo = Vmo::anonymous(&owner, 8192, source.clone()).unwrap();
    child
        .map(&owner, &vmo, request(0, 8192), no_entropy)
        .unwrap();
    let address = UserPtr::new(8192 - 3);
    let mut output = [0xcc; 8];
    assert_eq!(
        space.copy_from_user(&mut output, address),
        Err(Status::INVALID_ADDRESS)
    );
    assert_eq!(output, [0xcc; 8]);
    for va in [4096, 8192] {
        space.fault(va, FaultAccess::Write).unwrap();
    }
    backend.fail(true);
    space.copy_to_user(address, &[7; 8]).unwrap();
    space.copy_from_user(&mut output, address).unwrap();
    assert_eq!(output, [7; 8]);
    backend.fail(false);
    child.protect(8192, 4096, MapFlags::USER_RO).unwrap();
    assert_eq!(
        space.copy_to_user(address, &[9; 8]),
        Err(Status::INVALID_ADDRESS)
    );
    // Permission changes retire affected PTEs; fault the new read-only leaf.
    space.fault(8192, FaultAccess::Read).unwrap();
    space.copy_from_user(&mut output, address).unwrap();
    assert_eq!(output, [9, 9, 9, 7, 7, 7, 7, 7]);
    child.unmap(8192, 4096).unwrap();
    output.fill(0xcc);
    assert_eq!(
        space.copy_from_user(&mut output, address),
        Err(Status::INVALID_ADDRESS)
    );
    assert_eq!(output, [9, 9, 9, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc]);
    assert_eq!(
        child.copy_from_user(&mut output, address),
        Err(Status::BAD_STATE)
    );
    for invalid in [0, u64::MAX, (1 << 48) - 4] {
        output.fill(0xaa);
        assert_eq!(
            space.copy_from_user(&mut output, UserPtr::new(invalid)),
            Err(Status::INVALID_ADDRESS)
        );
        assert_eq!(output, [0xaa; 8]);
    }
    assert_eq!(space.copy_to_user(UserPtr::new(0), &[]), Ok(()));
    owner.begin_dispose();
    assert_eq!(space.copy_to_user(address, &[1]), Err(Status::BAD_STATE));
    drop((space, child, vmo));
    recovered(backend, owner, source);
}

#[test]
fn disposal_waits_until_user_copy_releases_owned_table_and_pages() {
    let (backend, owner, source) = fixture();
    let owner = Arc::new(owner);
    let space = root(&owner, &source);
    let vmo = Vmo::anonymous(&owner, 4096, source.clone()).unwrap();
    vmo.write_page(0, &[0x6b; 8]).unwrap();
    space
        .map(&owner, &vmo, request(0, 4096), no_entropy)
        .unwrap();
    space.fault(4096, FaultAccess::Read).unwrap();
    let pause = Pause::new();
    *source.0.copy_pause.lock().unwrap() = Some(pause.clone());
    let copying = space.clone();
    let copier = std::thread::spawn(move || {
        let mut bytes = [0; 8];
        copying
            .copy_from_user(&mut bytes, UserPtr::new(4096))
            .map(|()| bytes)
    });
    pause.entered.wait();
    let closer = owner.clone();
    let done = Arc::new(AtomicBool::new(false));
    let finished = done.clone();
    let disposer = std::thread::spawn(move || {
        closer.begin_dispose();
        finished.store(true, Ordering::SeqCst);
    });
    while owner.info().state == ScopeState::Active {
        std::thread::yield_now();
    }
    assert!(!done.load(Ordering::SeqCst));
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 1);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 1);
    pause.resume.wait();
    assert_eq!(copier.join().unwrap(), Ok([0x6b; 8]));
    disposer.join().unwrap();
    assert_eq!(source.0.tables.load(Ordering::Relaxed), 0);
    assert_eq!(source.0.frames.load(Ordering::Relaxed), 0);
    drop((vmo, space, pause));
    recovered(backend, Arc::try_unwrap(owner).ok().unwrap(), source);
}
