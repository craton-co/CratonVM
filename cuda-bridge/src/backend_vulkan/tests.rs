use super::*;

#[test]
fn cpu_devices_need_an_explicit_opt_in() {
    use vk::PhysicalDeviceType as T;
    assert_eq!(device_rank(T::CPU, false), None);
    assert!(device_rank(T::CPU, true).is_some());
    let order: Vec<_> = [T::CPU, T::INTEGRATED_GPU, T::DISCRETE_GPU]
        .iter()
        .map(|t| device_rank(*t, true).unwrap())
        .collect();
    assert!(
        order[2] < order[1] && order[1] < order[0],
        "discrete, then integrated, then cpu"
    );
}

#[test]
fn push_constants_follow_natural_alignment() {
    // i32, f64, i32: the f64 starts at 8, the last i32 at 16.
    let mut block = Vec::new();
    push_scalar(&mut block, &1i32.to_le_bytes());
    push_scalar(&mut block, &2.0f64.to_le_bytes());
    push_scalar(&mut block, &3i32.to_le_bytes());
    assert_eq!(block.len(), 20);
    assert_eq!(&block[8..16], &2.0f64.to_le_bytes());
    assert_eq!(&block[16..20], &3i32.to_le_bytes());
}

#[test]
fn entry_point_names_are_read_from_the_binary() {
    // Header, then `OpEntryPoint GLCompute %1 "vadd"` and one other opcode.
    let mut w = vec![0x0723_0203, 0x0001_0300, 0, 10, 0];
    let name = u32::from_le_bytes(*b"vadd");
    w.extend([(5 << 16) | 15, 5, 1, name, 0]);
    w.extend([(2 << 16) | 17, 1]);
    assert_eq!(entry_points(&w), vec!["vadd".to_string()]);
    assert!(
        entry_points(&w[..7]).is_empty(),
        "a truncated instruction stops the scan"
    );
}

#[test]
fn memory_type_must_have_every_wanted_flag() {
    use vk::MemoryPropertyFlags as F;
    let mut mem = vk::PhysicalDeviceMemoryProperties {
        memory_type_count: 2,
        ..Default::default()
    };
    mem.memory_types[0].property_flags = F::DEVICE_LOCAL;
    mem.memory_types[1].property_flags = F::HOST_VISIBLE | F::HOST_COHERENT;
    let want = F::HOST_VISIBLE | F::HOST_COHERENT;
    assert_eq!(pick_memory_type(&mem, 0b11, want), Some(1));
    assert_eq!(
        pick_memory_type(&mem, 0b01, want),
        None,
        "type 1 not allowed by the buffer"
    );
    assert!(
        memory_preferences().iter().all(|f| f.contains(want)),
        "always mappable"
    );
}
