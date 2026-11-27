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

pub fn arrange(tasks: &mut [Task]) {
  tasks.sort_by_key(|task| {
    let s = stream(task);
    let seq = value(task, "seq").parse::<u64>().unwrap_or(u64::MAX);
    let priority = match task.priority().map(String::as_str) {
      Some("H") => 0,
      Some("M") => 1,
      Some("L") => 2,
      _ => 3,
    };
    (has_tag(task, "settled"), s == "other", s, seq, priority, *task.uuid())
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
    }
    t.uda_mut().insert("seq".into(), UDAValue::U64(seq));
    if settled {
      t.set_tags(Some(vec!["settled".to_string()]));
    }
    t
  }
  #[test]
  fn priority_breaks_sequence_ties() {
    let mut low = task(1, "alpha", 1, false);
    low.set_priority(Some("L"));
    let mut high = task(2, "alpha", 1, false);
    high.set_priority(Some("H"));
    let mut rows = vec![low, high];
    arrange(&mut rows);
    assert_eq!(rows[0].uuid().as_u128(), 2);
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
    arrange(&mut rows);
    assert_eq!(rows.iter().map(|t| t.uuid().as_u128()).collect::<Vec<_>>(), vec![4, 2, 5, 1, 3]);
  }
}
