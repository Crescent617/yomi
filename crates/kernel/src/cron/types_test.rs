use super::CronSchedule;

fn date_pinned(source: &str) -> bool {
    let schedule = "0 0 9 * * *".parse::<croner::Cron>().unwrap();
    CronSchedule {
        schedule,
        source: source.to_string(),
    }
    .is_date_specific_without_year()
}

#[test]
fn date_specific_without_year_exact_predicate() {
    for source in [
        "18 9 2 9 *",
        "0 18 9 2 9 *",
        "0 18 9 2 9 * *",
        "0 18 9 2 9 * */2",
        "0 18 9 2 9 * 27",
        "0 18 9 2 9 * 202*",
        "0 18 9 2 9 * 2027-2030",
        "0 18 9 2 9 * ２０２７",
        "@yearly",
        "@annually",
        "@YEARLY",
    ] {
        assert!(date_pinned(source), "{source} must be date-pinned");
    }

    for source in [
        "0 9 1-5 9 *",
        "0 9 1,15 9 *",
        "0 9 */2 9 *",
        "0 9 ? 9 *",
        "0 9 2 */2 *",
        "0 18 9 2 9 * 2027",
        "@monthly",
        "@weekly",
    ] {
        assert!(!date_pinned(source), "{source} must not be date-pinned");
    }
}
