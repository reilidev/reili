/// Matches `value` in full against `pattern`, where `*` stands for zero or more characters.
pub(crate) fn wildcard_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }

    if !pattern.contains('*') {
        return pattern == value;
    }

    let starts_with_wildcard = pattern.starts_with('*');
    let ends_with_wildcard = pattern.ends_with('*');
    let parts: Vec<&str> = pattern.split('*').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() {
        return true;
    }

    let mut remainder = value;
    let mut next_part_index = 0;

    if !starts_with_wildcard {
        let first_part = parts[0];
        if !remainder.starts_with(first_part) {
            return false;
        }
        remainder = &remainder[first_part.len()..];
        next_part_index = 1;
    }

    for part in &parts[next_part_index..] {
        let Some(position) = remainder.find(part) else {
            return false;
        };
        remainder = &remainder[position + part.len()..];
    }

    ends_with_wildcard || value.ends_with(parts[parts.len() - 1])
}
