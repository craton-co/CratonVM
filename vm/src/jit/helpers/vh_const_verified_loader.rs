use crate::vm::SharedVm;
use cratonvm_types::ClassId;

/// JIT round 21, lane vhcae (VHCAE21-3 / R1): `1 +` the class's defining
/// loader's native id ONLY when the class was verified (not `-Xverify:none`,
/// not `skip_bytecode_verification`, not a hidden class, and not the boot
/// loader), `0` otherwise.
pub(super) fn vh_const_verified_loader(vm: &SharedVm, class_id: u32) -> i64 {
    if vm.config.skip_verification {
        return 0;
    }
    vm.classes
        .class_manager
        .try_read_untracked()
        .and_then(|cm| {
            let cid = ClassId::new(class_id);
            if cm.class_skip_bytecode_verification(cid) {
                return None;
            }
            let c = cm.get_class(cid)?;
            if c.is_hidden() || c.loader_id == cratonvm_types::ClassLoaderId::Bootstrap {
                return None;
            }
            Some(i64::from(c.loader_id.to_native_id()) + 1)
        })
        .unwrap_or(0)
}
