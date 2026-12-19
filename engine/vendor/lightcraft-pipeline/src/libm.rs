// why: Apple's libm (macOS arm64) computes `exp2f`, `expf` and `log2f` in double precision from these tables; the
// GPU develop stage repeats those steps in integer arithmetic, which makes the same floats the CPU stage gets

const EXP_TABLE: [u64; 128] = [
    0x3ff0_0000_0000_0000, 0x3fef_f63d_a9fb_3335, 0x3fef_ec9a_3e77_8061, 0x3fef_e315_e86e_7f85,
    0x3fef_d9b0_d315_8574, 0x3fef_d06b_29dd_f6de, 0x3fef_c745_1875_9bc8, 0x3fef_be3e_cac6_f383,
    0x3fef_b558_6cf9_890f, 0x3fef_ac92_2b72_47f7, 0x3fef_a3ec_32d3_d1a2, 0x3fef_9b66_affe_d31b,
    0x3fef_9301_d012_5b51, 0x3fef_8abd_c06c_31cc, 0x3fef_829a_aea9_2de0, 0x3fef_7a98_c8a5_8e51,
    0x3fef_72b8_3c7d_517b, 0x3fef_6af9_388c_8dea, 0x3fef_635b_eb6f_cb75, 0x3fef_5be0_8404_5cd4,
    0x3fef_5487_3168_b9aa, 0x3fef_4d50_22fc_d91d, 0x3fef_463b_8862_8cd6, 0x3fef_3f49_917d_dc96,
    0x3fef_387a_6e75_6238, 0x3fef_31ce_4fb2_a63f, 0x3fef_2b45_65e2_7cdd, 0x3fef_24df_e1f5_6381,
    0x3fef_1e9d_f51f_dee1, 0x3fef_187f_d0da_d990, 0x3fef_1285_a6e4_030b, 0x3fef_0caf_a93e_2f56,
    0x3fef_06fe_0a31_b715, 0x3fef_0170_fc4c_d831, 0x3fee_fc08_b264_16ff, 0x3fee_f6c5_5f92_9ff1,
    0x3fee_f1a7_373a_a9cb, 0x3fee_ecae_6d05_d866, 0x3fee_e7db_34e5_9ff7, 0x3fee_e32d_c313_a8e5,
    0x3fee_dea6_4c12_3422, 0x3fee_da45_04ac_801c, 0x3fee_d60a_21f7_2e2a, 0x3fee_d1f5_d950_a897,
    0x3fee_ce08_6061_892d, 0x3fee_ca41_ed1d_0057, 0x3fee_c6a2_b5c1_3cd0, 0x3fee_c32a_f0d7_d3de,
    0x3fee_bfda_d536_2a27, 0x3fee_bcb2_99fd_dd0d, 0x3fee_b9b2_769d_2ca7, 0x3fee_b6da_a2cf_6642,
    0x3fee_b42b_569d_4f82, 0x3fee_b1a4_ca5d_920f, 0x3fee_af47_36b5_27da, 0x3fee_ad12_d497_c7fd,
    0x3fee_ab07_dd48_5429, 0x3fee_a926_8a59_46b7, 0x3fee_a76f_15ad_2148, 0x3fee_a5e1_b976_dc09,
    0x3fee_a47e_b03a_5585, 0x3fee_a346_34cc_c320, 0x3fee_a238_8255_2225, 0x3fee_a155_d44c_a973,
    0x3fee_a09e_667f_3bcd, 0x3fee_a012_750b_dabf, 0x3fee_9fb2_3c65_1a2f, 0x3fee_9f7d_f951_9484,
    0x3fee_9f75_e8ec_5f74, 0x3fee_9f9a_48a5_8174, 0x3fee_9feb_5642_67c9, 0x3fee_a069_4fde_5d3f,
    0x3fee_a114_73eb_0187, 0x3fee_a1ed_0130_c132, 0x3fee_a2f3_36cf_4e62, 0x3fee_a427_543e_1a12,
    0x3fee_a589_994c_ce13, 0x3fee_a71a_4623_c7ad, 0x3fee_a8d9_9b44_92ed, 0x3fee_aac7_d98a_6699,
    0x3fee_ace5_422a_a0db, 0x3fee_af32_16b5_448c, 0x3fee_b1ae_9915_7736, 0x3fee_b45b_0b91_ffc6,
    0x3fee_b737_b0cd_c5e5, 0x3fee_ba44_cbc8_520f, 0x3fee_bd82_9fde_4e50, 0x3fee_c0f1_70ca_07ba,
    0x3fee_c491_82a3_f090, 0x3fee_c863_19e3_2323, 0x3fee_cc66_7b5d_e565, 0x3fee_d09b_ec4a_2d33,
    0x3fee_d503_b23e_255d, 0x3fee_d99e_1330_b358, 0x3fee_de6b_5579_fdbf, 0x3fee_e36b_bfd3_f37a,
    0x3fee_e89f_995a_d3ad, 0x3fee_ee07_298d_b666, 0x3fee_f3a2_b84f_15fb, 0x3fee_f972_8de5_593a,
    0x3fee_ff76_f2fb_5e47, 0x3fef_05b0_30a1_064a, 0x3fef_0c1e_904b_c1d2, 0x3fef_12c2_5bd7_1e09,
    0x3fef_199b_dd85_529c, 0x3fef_20ab_5fff_d07a, 0x3fef_27f1_2e57_d14b, 0x3fef_2f6d_9406_e7b5,
    0x3fef_3720_dcef_9069, 0x3fef_3f0b_555d_c3fa, 0x3fef_472d_4a07_897c, 0x3fef_4f87_080d_89f2,
    0x3fef_5818_dcfb_a487, 0x3fef_60e3_16c9_8398, 0x3fef_69e6_03db_3285, 0x3fef_7321_f301_b460,
    0x3fef_7c97_337b_9b5f, 0x3fef_8646_14f5_a129, 0x3fef_902e_e78b_3ff6, 0x3fef_9a51_fbc7_4c83,
    0x3fef_a4af_a2a4_90da, 0x3fef_af48_2d8e_67f1, 0x3fef_ba1b_ee61_5a27, 0x3fef_c52b_376b_ba97,
    0x3fef_d076_5b6e_4540, 0x3fef_dbfd_ad9c_be14, 0x3fef_e7c1_819e_90d8, 0x3fef_f3c2_2b8f_71f1,
];
const EXP2_POLY: [u64; 2] = [0x3fce_bfbd_ff30_d656, 0x3fe6_2e44_53e1_0dae];
const EXP_POLY: [u64; 2] = [0x3eee_bfbd_ff30_d656, 0x3f76_2e44_53e1_0dae];
const EXP2_SHIFT: u64 = 0x42c8_0000_0000_0000;
const EXP_SCALE: u64 = 0x4067_1547_652b_82fe;
const EXP_SHIFT: u64 = 0x4338_0000_0000_0000;
const LOG2_POLY: [u64; 4] = [0xbfd7_15a3_c1d1_bbdd, 0x3fde_c753_bab7_b7ce, 0xbfe7_1547_64ed_ed82, 0x3ff7_1547_6522_4725];
const LOG2_TABLE: [u64; 130] = [
    0x3ff0_0000_0000_0000, 0x0000_0000_0000_0000,
    0x3fef_81f8_1f82_71f1, 0x3f96_e796_85ac_8265,
    0x3fef_07c1_f07d_1862, 0x3fa6_bad3_7577_cdd3,
    0x3fee_9131_abf0_2f18, 0x3fb0_eb38_9fa9_0e92,
    0x3fee_1e1e_1e1e_a60d, 0x3fb6_63f6_fac2_9027,
    0x3fed_ae60_76b9_258d, 0x3fbb_c842_40b2_284b,
    0x3fed_41d4_1d41_2575, 0x3fc0_8c58_8cde_c84a,
    0x3fec_d856_8902_a484, 0x3fc3_2ae9_e27e_d85b,
    0x3fec_71c7_1c70_f96e, 0x3fc5_c01a_3a01_0dd7,
    0x3fec_0e07_0382_101d, 0x3fc8_4c2b_d02c_fa24,
    0x3feb_acf9_14c2_54af, 0x3fca_cf5e_2db0_e9de,
    0x3feb_4e81_b4e7_482e, 0x3fcd_49ee_4c37_ed36,
    0x3fea_f286_bca1_e09f, 0x3fcf_bc16_b901_1514,
    0x3fea_98ef_606a_9dbf, 0x3fd1_1307_dad2_4218,
    0x3fea_41a4_1a41_297d, 0x3fd2_4407_ab0f_b668,
    0x3fe9_ec8e_9510_5eca, 0x3fd3_7124_cea4_34fc,
    0x3fe9_9999_9998_b16f, 0x3fd4_9a78_4bd0_60e8,
    0x3fe9_48b0_fcd6_5c4a, 0x3fd5_c01a_39fd_db95,
    0x3fe8_f9c1_8f9c_4c0f, 0x3fd6_e221_cd9c_5005,
    0x3fe8_acb9_0f6c_0b26, 0x3fd8_00a5_6315_c472,
    0x3fe8_6186_1860_d371, 0x3fd9_1bba_8921_bb9c,
    0x3fe8_1818_1817_71e6, 0x3fda_3376_0a81_dd34,
    0x3fe7_d05f_417d_d809, 0x3fdb_47eb_f735_5417,
    0x3fe7_8a4c_8179_3167, 0x3fdc_592f_ad27_33c7,
    0x3fe7_45d1_745d_f36f, 0x3fdd_6753_e02f_8097,
    0x3fe7_02e0_5c0a_9328, 0x3fde_726a_a1eb_10ed,
    0x3fe6_c16c_16c1_9bf9, 0x3fdf_7a85_68ca_4484,
    0x3fe6_8168_1681_70b4, 0x3fe0_3fda_8b97_87d3,
    0x3fe6_42c8_590c_06b4, 0x3fe0_c105_00d4_5f16,
    0x3fe6_0581_6058_6486, 0x3fe1_40c9_faa1_40b1,
    0x3fe5_c988_2b93_331f, 0x3fe1_bf31_1e95_865b,
    0x3fe5_8ed2_3081_846a, 0x3fe2_3c41_d426_caa7,
    0x3fe5_5555_5555_65b2, 0xbfda_8ff9_7181_512f,
    0x3fe5_1d07_eae2_5f1e, 0xbfd9_9b07_2a94_29c1,
    0x3fe4_e5e0_a72e_b123, 0xbfd8_a898_0abe_49ad,
    0x3fe4_afd6_a052_aff3, 0xbfd7_b89f_02ce_e5ec,
    0x3fe4_7ae1_47ae_2fd2, 0xbfd6_cb0f_6866_442d,
    0x3fe4_46f8_6562_8c84, 0xbfd5_dfdc_f1ed_4d52,
    0x3fe4_1414_1413_acbe, 0xbfd4_f6fb_b2cc_ea65,
    0x3fe3_e22c_bce4_861e, 0xbfd4_1060_17c3_4a9b,
    0x3fe3_b13b_13b1_ac72, 0xbfd3_2bfe_e373_01f7,
    0x3fe3_8138_1380_a51e, 0xbfd2_49cd_2b11_15be,
    0x3fe3_521c_fb2c_1f3a, 0xbfd1_69c0_5367_0ce7,
    0x3fe3_23e3_4a2b_fc50, 0xbfd0_8bce_0d9a_6a96,
    0x3fe2_f684_bda0_ad76, 0xbfcf_5fd8_a901_4cc3,
    0x3fe2_c9fb_4d80_3821, 0xbfcd_ac22_d3da_ded7,
    0x3fe2_9e41_29e3_a3ef, 0xbfcb_fc67_a7fb_aaf8,
    0x3fe2_7350_b882_09ac, 0xbfca_5094_b556_02c6,
    0x3fe2_4924_9249_dbc3, 0xbfc8_a898_0ac6_f736,
    0x3fe2_1fb7_8122_7c5a, 0xbfc7_0460_31cc_c0b5,
    0x3fe1_f704_7dc0_1f7d, 0xbfc5_63dc_29f5_65bb,
    0x3fe1_cf06_ada3_6398, 0xbfc3_c6fb_6516_0ac7,
    0x3fe1_a7b9_611b_19bc, 0xbfc2_2dad_c2b1_aabf,
    0x3fe1_8118_1180_a9e7, 0xbfc0_97e3_8ce1_7c11,
    0x3fe1_5b1e_5f74_bdc8, 0xbfbe_0b1a_e8ea_3d3a,
    0x3fe1_35c8_1135_9e80, 0xbfba_ed39_1ab2_eb45,
    0x3fe1_1111_1110_e212, 0xbfb7_d604_96cb_c247,
    0x3fe0_ecf5_6be6_48da, 0xbfb4_c560_fe61_8ce8,
    0x3fe0_c971_4fbb_f1a4, 0xbfb1_bb32_a5ec_5767,
    0x3fe0_a681_0a68_1e3a, 0xbfad_6ebd_1f22_4645,
    0x3fe0_8421_0842_6a0d, 0xbfa7_7394_c9e8_fd24,
    0x3fe0_624d_d2f2_6f2d, 0xbfa1_84b8_e4e8_2535,
    0x3fe0_4104_1041_7bc2, 0xbf97_43ee_8649_b454,
    0x3fe0_2040_8102_6480, 0xbf87_2c7b_a254_7e55,
    0x3fe0_0000_0000_0000, 0x0000_0000_0000_0000,
];
const LOG2_OFFSET: u32 = 0xc0c10000;

fn double(bits: u64) -> f64 {
    f64::from_bits(bits)
}

fn scaled(k: u64) -> f64 {
    double(EXP_TABLE[(k & 127) as usize].wrapping_add(k << 45))
}

fn exp2_by_table(x: f32) -> f32 {
    let xd = f64::from(x);
    let shift = double(EXP2_SHIFT);
    let rounded = xd + shift;
    let r = xd - (rounded - shift);
    let s = scaled(rounded.to_bits());
    let p = double(EXP2_POLY[0]).mul_add(r, double(EXP2_POLY[1])) * r;
    p.mul_add(s, s) as f32
}

fn exp_by_table(x: f32) -> f32 {
    let xd = f64::from(x);
    let scale = double(EXP_SCALE);
    let rounded = scale.mul_add(xd, double(EXP_SHIFT));
    let r = scale.mul_add(xd, -(rounded - double(EXP_SHIFT)));
    let s = scaled(rounded.to_bits());
    let p = double(EXP_POLY[0]).mul_add(r, double(EXP_POLY[1])) * r;
    p.mul_add(s, s) as f32
}

fn log2_by_table(x: f32) -> f32 {
    let bits = x.to_bits();
    let e = (LOG2_OFFSET.wrapping_add(bits) as i32) >> 23;
    let mantissa = bits & 0x7f_ffff;
    let at = 2 * ((mantissa + 0x1_0000) >> 17) as usize;
    let m = f64::from(f32::from_bits(mantissa | 0x3f80_0000));
    let z = m.mul_add(double(LOG2_TABLE[at]), -1.0);
    let p = LOG2_POLY[1..].iter().fold(double(LOG2_POLY[0]), |acc, c| z.mul_add(acc, double(*c)));
    (f64::from(e) + z.mul_add(p, double(LOG2_TABLE[at + 1]))) as f32
}

pub fn matches_platform() -> bool {
    static MATCHES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MATCHES.get_or_init(|| {
        let samples = |lo: f32, hi: f32| (0..=4096).map(move |k| lo + (hi - lo) * k as f32 / 4096.0);
        samples(-40.0, 40.0).chain(samples(-1e-3, 1e-3)).all(|x| exp2_by_table(x).to_bits() == x.exp2().to_bits())
            && samples(-80.0, 40.0).chain(samples(-1e-3, 1e-3)).all(|x| exp_by_table(x).to_bits() == x.exp().to_bits())
            && samples(1e-7, 64.0).chain(samples(0.99, 1.01)).all(|x| log2_by_table(x).to_bits() == x.log2().to_bits())
    })
}

fn split(d: f64) -> [u32; 3] {
    let high = d as f32;
    let low = (d - f64::from(high)) as f32;
    [high.to_bits(), low.to_bits(), ((d - f64::from(high) - f64::from(low)) as f32).to_bits()]
}

fn exp_entries() -> impl Iterator<Item = u64> {
    EXP_TABLE.iter().enumerate().map(|(i, t)| t.wrapping_add((i as u64) << 45))
}

pub fn words() -> Vec<u32> {
    let doubles = exp_entries().chain(EXP2_POLY).chain(EXP_POLY).chain([EXP_SCALE, EXP_SHIFT]).chain(LOG2_POLY).chain(LOG2_TABLE);
    let pairs = exp_entries().chain(EXP2_POLY).chain(EXP_POLY).map(double).map(split).flat_map(|[h, l, _]| [h, l]);
    let tail = LOG2_POLY.into_iter().chain(LOG2_TABLE).map(double).map(split).flat_map(|[h, l, _]| [h, l]);
    doubles
        .flat_map(|d| [d as u32, (d >> 32) as u32])
        .chain([LOG2_OFFSET])
        .chain(pairs)
        .chain(split(double(EXP_SCALE)))
        .chain(tail)
        .collect()
}

