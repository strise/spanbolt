use spanbolt_storage::json_number::double_text;

#[test]
fn double_text_matches_nlohmann() {
    let data = include_str!("data/json_double_text.txt");
    let mut n = 0;
    for line in data.lines().filter(|l| !l.starts_with('#')) {
        let (bits, want) = line.split_once(' ').expect("bits and text");
        let x = f64::from_bits(u64::from_str_radix(bits, 16).expect("hex bits"));
        assert_eq!(double_text(x), want, "bits {bits}");
        n += 1;
    }
    assert!(n > 3000);
}
