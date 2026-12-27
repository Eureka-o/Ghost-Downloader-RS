/// Decimal units are shared by the browser panel, preferences and task details.
pub fn format_bytes(bytes:u64)->String {
    const UNITS:[&str;7] = ["B","KB","MB","GB","TB","PB","EB"];
    let mut n=bytes as f64;
    let mut i=0;
    while n>=1000.0 && i+1<UNITS.len() {n/=1000.0;i+=1;}
    let value = if i==0 { bytes.to_string() } else {format!("{n:.2}").trim_end_matches('0').trim_end_matches('.').to_owned()};
    format!("{value} {}",UNITS[i])
}

#[test]
fn decimal_units_match_network_rates(){
    assert_eq!(format_bytes(999),"999 B");
    assert_eq!(format_bytes(1_000_000_000),"1 GB");
    assert_eq!(format_speed(1_500_000),"1.5 MB/s");
}

pub fn format_speed(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}

pub fn format_eta(secs: Option<u64>) -> String {
    let Some(s) = secs else {
        return "--".to_string();
    };
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else if s >= 60 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}
