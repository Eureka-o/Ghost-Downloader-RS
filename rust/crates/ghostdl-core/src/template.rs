// SPDX-License-Identifier: GPL-3.0-only
//! Optional, explicit expansion of the bracket and brace syntax used by Ghost Downloader.
//! Ordinary URLs, in particular IPv6 literals, never pass through this parser implicitly.

const LIMIT: usize = 1000;
const BYTES: usize = 512 * 1024;
const TOO_MANY: &str = "展开后超过 1000 个链接或文本过长，请缩小范围。";

fn range(spec:&str)->Result<Option<Vec<String>>,&'static str>{
    let Some((start,rest))=spec.split_once('-')else{return Ok(None)};
    let (end,step)=rest.split_once(':').unwrap_or((rest,"1"));
    let Ok(step)=step.trim().parse::<u64>() else{return Ok(None)};
    if step==0{return Ok(None)}
    let (start,end)=(start.trim(),end.trim());
    if start.is_empty()||end.is_empty(){return Ok(None)}
    let numbers=start.bytes().chain(end.bytes()).all(|c|c.is_ascii_digit());
    let (first,last,pad)=if numbers{
        let first=start.parse::<u64>().map_err(|_|TOO_MANY)?;
        let last=end.parse::<u64>().map_err(|_|TOO_MANY)?;
        let pad=if start.starts_with('0')&&start.len()>1{start.len()}else{0};
        if pad>64{return Err(TOO_MANY)}
        (first,last,pad)
    }else if start.len()==1&&end.len()==1&&
        ((start.bytes().chain(end.bytes()).all(|c|c.is_ascii_lowercase()))||
        (start.bytes().chain(end.bytes()).all(|c|c.is_ascii_uppercase()))){
        (start.as_bytes()[0] as u64,end.as_bytes()[0] as u64,0)
    }else{return Ok(None)};
    if first>last{return Ok(None)}
    let extra=(last-first)/step;
    if extra>=LIMIT as u64{return Err(TOO_MANY)}
    Ok(Some((0..=extra).map(|i|{
        let n=first+i*step;
        if numbers{format!("{n:0pad$}")}else{(n as u8 as char).to_string()}
    }).collect()))
}

pub fn expand(text:&str)->Result<Vec<String>,&'static str>{
    if text.len()>BYTES{return Err(TOO_MANY)}
    let mut result=Vec::new();
    let mut used=0;
    for line in text.lines().map(str::trim).filter(|s|!s.is_empty()){
        let mut parts=vec![String::new()];
        let mut rest=line;
        let mut tokens=0;
        while let Some(at)=rest.find(['[','{']){
            let open=rest.as_bytes()[at];
            let Some(end)=rest[at+1..].find(if open==b'['{']'}else{'}'}).map(|i|at+1+i) else{break};
            tokens+=1;
            if tokens>128{return Err(TOO_MANY)}
            let content=&rest[at+1..end];
            let values=if open==b'[' {range(content)?}else if content.is_empty(){None}else{
                let values=content.split(',').map(str::trim).filter(|s|!s.is_empty()).take(LIMIT+1)
                    .map(str::to_owned).collect::<Vec<_>>();
                if values.is_empty(){return Err("列表中请至少填写一项。")}
                Some(values)
            }.unwrap_or_else(||vec![rest[at..=end].to_owned()]);
            let count=parts.len().saturating_mul(values.len());
            if count+result.len()>LIMIT{return Err(TOO_MANY)}
            let previous=parts.iter().map(String::len).sum::<usize>();
            let added=values.iter().map(String::len).sum::<usize>();
            if used+previous*values.len()+parts.len()*added+at*count>BYTES{return Err(TOO_MANY)}
            let mut next=Vec::with_capacity(count);
            for prefix in parts{
                for choice in &values{
                    next.push(format!("{prefix}{}{choice}",&rest[..at]));
                }
            }
            parts=next;
            rest=&rest[end+1..];
        }
        for mut prefix in parts{
            used+=prefix.len()+rest.len()+2;
            if used>BYTES||result.len()>=LIMIT{return Err(TOO_MANY)}
            prefix.push_str(rest);
            result.push(prefix);
        }
    }
    if result.is_empty(){return Err("请先填写链接模板。")}
    Ok(result)
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn combined_ranges_lists_padding_step_and_order(){
        assert_eq!(expand(" {a,b}/[007-009:2]/[A-C:2] \nitem-[a-b]").unwrap(),
        ["a/007/A","a/007/C","a/009/A","a/009/C","b/007/A","b/007/C","b/009/A","b/009/C","item-a","item-b"]);
        assert_eq!(expand("https://[::1]/[9-11].bin").unwrap(),
            ["https://[::1]/9.bin","https://[::1]/10.bin","https://[::1]/11.bin"]);
    }
    #[test]
    fn prevents_allocation_attacks_and_preserves_non_ranges(){
        assert!(expand("[1-99999999999999999]").is_err());
        assert!(expand("[a-z][a-z][a-z]").is_err());
        assert!(expand(&format!("{}[1-900]","x".repeat(8192))).is_err());
        assert_eq!(expand("[a-B]/[0-2:0]/[4-2]/[tag]").unwrap(),["[a-B]/[0-2:0]/[4-2]/[tag]"]);
        assert_eq!(expand("[18446744073709551615-18446744073709551615]").unwrap(),["18446744073709551615"]);
    }
}
