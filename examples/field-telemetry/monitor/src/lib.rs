include!("../generated/readings.rs");

/// Mean temperature over healthy readings, in milli-degrees Celsius.
pub fn healthy_mean(records: &[&str]) -> Result<Option<i64>, String> {
    let readings = records.iter().map(|r| Reading::parse(r)).collect::<Result<Vec<_>, _>>()?;
    let healthy: Vec<_> = readings.iter().filter(|r| r.ok).collect();
    if healthy.is_empty() {
        return Ok(None);
    }
    Ok(Some(healthy.iter().map(|r| r.celsius_milli).sum::<i64>() / healthy.len() as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_only_healthy_sensors() {
        let records = [
            "sensor=a;celsius_milli=21000;ok=true",
            "sensor=b;celsius_milli=23000;ok=true",
            "sensor=c;celsius_milli=99000;ok=false",
        ];
        assert_eq!(healthy_mean(&records), Ok(Some(22000)));
    }

    #[test]
    fn rejects_mistyped_and_missing_fields() {
        assert_eq!(
            Reading::parse("sensor=a;celsius_milli=warm;ok=true"),
            Err("celsius_milli: expected integer".to_string())
        );
        assert_eq!(Reading::parse("sensor=a;ok=true"), Err("celsius_milli: missing".to_string()));
    }

    #[test]
    fn rejects_unknown_fields() {
        let err = Reading::parse("sensor=a;celsius_milli=1;ok=true;humidity=3").unwrap_err();
        assert_eq!(err, "humidity: unknown field");
    }

    #[test]
    fn contract_field_order_is_stable() {
        assert_eq!(&Reading::FIELDS[..3], &["sensor", "celsius_milli", "ok"]);
    }
}
