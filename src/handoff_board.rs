use crate::project_tree::has_tag;
use task_hookrs::{task::Task, uda::UDAValue};

pub fn value(task: &Task, key: &str) -> String {
  match task.uda().get(key) {
    Some(UDAValue::Str(v)) => v.clone(),
    Some(UDAValue::U64(v)) => v.to_string(),
    Some(UDAValue::F64(v)) => v.to_string(),
    None => String::new(),
  }
}

pub fn stream(task: &Task) -> String {
  let s = value(task, "stream");
  if s.trim().is_empty() { "other".into() } else { s }
}

pub fn status_line(root: &std::path::Path, name: &str) -> Option<String> {
  if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
    return None;
  }
  let contents = std::fs::read_to_string(root.join(format!("{name}.status"))).ok()?;
  contents.lines().next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

pub fn heading(name: &str) -> String {
  let state = std::env::var_os("XDG_STATE_HOME")
    .map(std::path::PathBuf::from)
    .or_else(|| std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".local/state")));
  state
    .and_then(|root| status_line(&root.join("gordon/streams"), name))
    .unwrap_or_else(|| name.to_string())
}

pub fn is_handoffs(report: &str) -> bool {
  matches!(
    report,
    "handoffs" | "handoffs-area" | "handoffs-kind" | "handoffs-issue" | "handoffs-slack"
  )
}

fn slack_draft(task: &Task) -> bool {
  has_tag(task, "draft")
    && task
      .annotations()
      .into_iter()
      .flatten()
      .filter(|note| note.description().trim_start().to_lowercase().starts_with("target:"))
      .max_by_key(|note| **note.entry())
      .is_some_and(|note| note.description().trim_start()[7..].trim_start().starts_with("slack:"))
}

pub fn arrange(tasks: &mut Vec<Task>, report: &str) {
  if report == "handoffs-slack" {
    tasks.retain(slack_draft);
  }
  fn priority(task: &Task) -> u8 {
    match task.priority().map(String::as_str) {
      Some("H") => 0,
      Some("M") => 1,
      Some("L") => 2,
      _ => 3,
    }
  }
  tasks.sort_by(|a, b| {
    let slack_a = report == "handoffs" && slack_draft(a);
    let slack_b = report == "handoffs" && slack_draft(b);
    let slack = slack_b.cmp(&slack_a);
    let settled = has_tag(a, "settled").cmp(&has_tag(b, "settled"));
    let primary = match report {
      "handoffs-area" => {
        let sa = value(a, "area");
        let sb = value(b, "area");
        sa.is_empty().cmp(&sb.is_empty()).then_with(|| sa.cmp(&sb)).then_with(|| {
          value(a, "seq")
            .parse::<u64>()
            .unwrap_or(u64::MAX)
            .cmp(&value(b, "seq").parse::<u64>().unwrap_or(u64::MAX))
        })
      }
      "handoffs-kind" => value(a, "kind").cmp(&value(b, "kind")),
      "handoffs-issue" => {
        let ia = value(a, "issue");
        let ib = value(b, "issue");
        ia.is_empty().cmp(&ib.is_empty()).then_with(|| ia.cmp(&ib))
      }
      _ => std::cmp::Ordering::Equal,
    };
    settled
      .then(slack)
      .then(primary)
      .then_with(|| priority(a).cmp(&priority(b)))
      .then_with(|| (**b.entry()).cmp(&**a.entry()))
      .then_with(|| a.uuid().cmp(b.uuid()))
  });
}

#[cfg(test)]
mod tests {
  use super::*;
  use chrono::NaiveDate;
  use task_hookrs::{date::Date, task::TaskBuilder};
  use uuid::Uuid;
  fn task(id: u128, stream: &str, seq: u64, settled: bool) -> Task {
    let mut t = TaskBuilder::default()
      .uuid(Uuid::from_u128(id))
      .id(Some(id as u64))
      .description(format!("task {id}"))
      .entry(Date::from(NaiveDate::from_ymd_opt(2020, 1, 1).unwrap().and_hms_opt(0, 0, 0).unwrap()))
      .build()
      .unwrap();
    if !stream.is_empty() {
      t.uda_mut().insert("stream".into(), UDAValue::Str(stream.into()));
      t.uda_mut().insert("area".into(), UDAValue::Str(stream.into()));
    }
    t.uda_mut().insert("seq".into(), UDAValue::U64(seq));
    if settled {
      t.set_tags(Some(vec!["settled".to_string()]));
    }
    t
  }
  #[test]
  fn status_reads_one_line_and_rejects_paths() {
    let dir = std::env::temp_dir().join(format!("handoff-status-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("verifier.status"), "verifier: staging running\nignored\n").unwrap();
    assert_eq!(status_line(&dir, "verifier").as_deref(), Some("verifier: staging running"));
    assert_eq!(status_line(&dir, "../verifier"), None);
    assert_eq!(status_line(&dir, "missing"), None);
    std::fs::remove_dir_all(dir).unwrap();
  }
  #[test]
  fn priority_breaks_sequence_ties() {
    let mut low = task(1, "alpha", 1, false);
    low.set_priority(Some("L"));
    let mut high = task(2, "alpha", 1, false);
    high.set_priority(Some("H"));
    let mut rows = vec![low, high];
    arrange(&mut rows, "handoffs-kind");
    assert_eq!(rows[0].uuid().as_u128(), 2);
  }
  #[test]
  fn reports_sort_by_area_kind_issue_and_priority() {
    let mut a = task(1, "B", 2, false);
    let mut b = task(2, "A", 1, false);
    a.uda_mut().insert("stream".into(), UDAValue::Str("A".into()));
    b.uda_mut().insert("stream".into(), UDAValue::Str("B".into()));
    a.set_priority(Some("H"));
    b.set_priority(Some("L"));
    a.uda_mut().insert("issue".into(), UDAValue::Str("Z-1".into()));
    b.uda_mut().insert("issue".into(), UDAValue::Str("A-1".into()));
    a.uda_mut().insert("kind".into(), UDAValue::Str("page".into()));
    b.uda_mut().insert("kind".into(), UDAValue::Str("ack".into()));
    for (report, expected) in [("handoffs", 1), ("handoffs-area", 2), ("handoffs-kind", 2), ("handoffs-issue", 2)] {
      let mut rows = vec![a.clone(), b.clone()];
      arrange(&mut rows, report);
      assert_eq!(rows[0].uuid().as_u128(), expected, "{report}");
    }
  }
  #[test]
  fn default_handoffs_put_slack_drafts_first() {
    use task_hookrs::annotation::Annotation;
    let mut normal = task(1, "", 1, false);
    normal.set_priority(Some("H"));
    let mut low = task(2, "", 1, false);
    low.set_priority(Some("L"));
    low.set_tags(Some(vec!["draft".to_string()]));
    low.set_annotations::<_, Annotation>(Some(vec![Annotation::new(low.entry().clone(), "target: slack:C/top".into())]));
    let mut high = task(3, "", 1, true);
    high.set_priority(Some("H"));
    high.set_tags(Some(vec!["draft".to_string(), "settled".to_string()]));
    high.set_annotations::<_, Annotation>(Some(vec![Annotation::new(high.entry().clone(), "target: slack:C/top".into())]));
    let mut rows = vec![normal, low, high];
    arrange(&mut rows, "handoffs");
    assert_eq!(rows.iter().map(|t| t.uuid().as_u128()).collect::<Vec<_>>(), vec![2, 1, 3]);
  }
  #[test]
  fn settled_slack_drafts_follow_unsettled_drafts_in_each_report() {
    use task_hookrs::annotation::Annotation;
    let slack = |id, settled, priority| {
      let mut row = task(id, "", 1, settled);
      row.set_priority(Some(priority));
      let mut tags = vec!["draft".to_string()];
      if settled {
        tags.push("settled".to_string());
      }
      row.set_tags(Some(tags));
      row.set_annotations::<_, Annotation>(Some(vec![Annotation::new(row.entry().clone(), "target: slack:C/top".into())]));
      row
    };
    for report in ["handoffs", "handoffs-slack", "handoffs-area", "handoffs-kind", "handoffs-issue"] {
      let mut rows = vec![slack(1, true, "H"), slack(2, false, "L")];
      arrange(&mut rows, report);
      assert_eq!(rows.iter().map(|t| t.uuid().as_u128()).collect::<Vec<_>>(), vec![2, 1], "{report}");
    }
  }
  #[test]
  fn slack_board_filters_and_sorts_drafts() {
    use task_hookrs::annotation::Annotation;
    assert!(is_handoffs("handoffs-slack"));

    let date = |day| Date::from(NaiveDate::from_ymd_opt(2020, 1, day).unwrap().and_hms_opt(0, 0, 0).unwrap());
    let slack = |id, priority, day, settled| {
      let mut row = task(id, "", 1, settled);
      *row.entry_mut() = date(day);
      row.set_priority(Some(priority));
      let mut tags = vec!["draft".to_string()];
      if settled {
        tags.push("settled".to_string());
      }
      row.set_tags(Some(tags));
      row.set_annotations::<_, Annotation>(Some(vec![Annotation::new(date(day), "target: slack:C/top".into())]));
      row
    };
    let mut retargeted = slack(6, "H", 1, false);
    retargeted.set_annotations::<_, Annotation>(Some(vec![
      Annotation::new(date(2), "target: email:person".into()),
      Annotation::new(date(1), "target: slack:C/top".into()),
    ]));
    let mut non_draft = task(7, "", 1, false);
    non_draft.set_annotations::<_, Annotation>(Some(vec![Annotation::new(date(1), "target: slack:C/top".into())]));
    let mut rows = vec![
      slack(1, "L", 3, false),
      slack(2, "H", 1, true),
      slack(3, "H", 1, false),
      slack(5, "H", 2, false),
      slack(4, "H", 2, false),
      retargeted,
      non_draft,
    ];
    arrange(&mut rows, "handoffs-slack");
    assert_eq!(rows.iter().map(|t| t.uuid().as_u128()).collect::<Vec<_>>(), vec![4, 5, 3, 1, 2]);
  }
  #[test]
  fn groups_orders_and_sinks_settled() {
    let mut rows = vec![
      task(1, "", 1, false),
      task(2, "alpha", 2, false),
      task(3, "alpha", 1, true),
      task(4, "alpha", 1, false),
      task(5, "beta", 1, false),
    ];
    arrange(&mut rows, "handoffs-area");
    assert_eq!(rows.iter().map(|t| t.uuid().as_u128()).collect::<Vec<_>>(), vec![4, 2, 5, 1, 3]);
  }
}
