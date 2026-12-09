use std::{collections::HashSet, error::Error, hash::Hash};

use anyhow::{Result, anyhow};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};

use crate::event::KeyCode;

#[derive(Serialize, Deserialize, Debug)]
pub struct KeyConfig {
  pub quit: KeyCode,
  pub refresh: KeyCode,
  pub gordon: KeyCode,
  pub answer: KeyCode,
  pub sync_issue: KeyCode,
  pub go_to_bottom: KeyCode,
  pub go_to_top: KeyCode,
  pub down: KeyCode,
  pub up: KeyCode,
  pub page_down: KeyCode,
  pub page_up: KeyCode,
  pub delete: KeyCode,
  pub done: KeyCode,
  pub start_stop: KeyCode,
  pub quick_tag: KeyCode,
  pub select: KeyCode,
  pub select_all: KeyCode,
  pub undo: KeyCode,
  pub edit: KeyCode,
  pub duplicate: KeyCode,
  pub modify: KeyCode,
  pub shell: KeyCode,
  pub log: KeyCode,
  pub add: KeyCode,
  pub annotate: KeyCode,
  pub help: KeyCode,
  pub filter: KeyCode,
  pub project_filter: KeyCode,
  pub zoom: KeyCode,
  pub transpose: KeyCode,
  pub context_menu: KeyCode,
  pub report_menu: KeyCode,
  pub next_tab: KeyCode,
  pub previous_tab: KeyCode,
  pub priority_h: KeyCode,
  pub priority_m: KeyCode,
  pub priority_l: KeyCode,
  pub priority_n: KeyCode,
  pub shortcut0: KeyCode,
  pub shortcut1: KeyCode,
  pub shortcut2: KeyCode,
  pub shortcut3: KeyCode,
  pub shortcut4: KeyCode,
  pub shortcut5: KeyCode,
  pub shortcut6: KeyCode,
  pub shortcut7: KeyCode,
  pub shortcut8: KeyCode,
  pub shortcut9: KeyCode,
}

impl Default for KeyConfig {
  fn default() -> Self {
    Self {
      quit: KeyCode::Char('q'),
      refresh: KeyCode::Ctrl('r'),
      gordon: KeyCode::Ctrl('g'),
      answer: KeyCode::Ctrl('a'),
      sync_issue: KeyCode::Char('S'),
      go_to_bottom: KeyCode::Char('G'),
      go_to_top: KeyCode::Char('g'),
      down: KeyCode::Char('j'),
      up: KeyCode::Char('k'),
      page_down: KeyCode::Char('J'),
      page_up: KeyCode::Char('K'),
      delete: KeyCode::Char('x'),
      done: KeyCode::Char('d'),
      start_stop: KeyCode::Char('s'),
      quick_tag: KeyCode::Char('t'),
      select: KeyCode::Char('v'),
      select_all: KeyCode::Char('V'),
      undo: KeyCode::Char('u'),
      edit: KeyCode::Char('e'),
      duplicate: KeyCode::Char('y'),
      modify: KeyCode::Char('m'),
      shell: KeyCode::Char('!'),
      log: KeyCode::Char('l'),
      add: KeyCode::Char('a'),
      annotate: KeyCode::Char('A'),
      help: KeyCode::Char('?'),
      filter: KeyCode::Char('/'),
      project_filter: KeyCode::Ctrl('p'),
      zoom: KeyCode::Char('z'),
      transpose: KeyCode::Char('\\'),
      context_menu: KeyCode::Char('c'),
      report_menu: KeyCode::Char('r'),
      next_tab: KeyCode::Char(']'),
      previous_tab: KeyCode::Char('['),
      priority_h: KeyCode::Char('H'),
      priority_m: KeyCode::Char('M'),
      priority_l: KeyCode::Char('L'),
      priority_n: KeyCode::Char('N'),
      shortcut0: KeyCode::Char('0'),
      shortcut1: KeyCode::Char('1'),
      shortcut2: KeyCode::Char('2'),
      shortcut3: KeyCode::Char('3'),
      shortcut4: KeyCode::Char('4'),
      shortcut5: KeyCode::Char('5'),
      shortcut6: KeyCode::Char('6'),
      shortcut7: KeyCode::Char('7'),
      shortcut8: KeyCode::Char('8'),
      shortcut9: KeyCode::Char('9'),
    }
  }
}

impl KeyConfig {
  pub fn new(data: &str) -> Result<Self> {
    let mut kc = Self::default();
    kc.update(data)?;
    Ok(kc)
  }

  pub fn update(&mut self, data: &str) -> Result<()> {
    let quit = Self::get_config("uda.taskwarrior-tui.keyconfig.quit", data);
    let refresh = Self::get_config("uda.taskwarrior-tui.keyconfig.refresh", data);
    let gordon = Self::get_config("uda.taskwarrior-tui.keyconfig.gordon", data);
    let answer = Self::get_config("uda.taskwarrior-tui.keyconfig.answer", data);
    let sync_issue = Self::get_config("uda.taskwarrior-tui.keyconfig.sync-issue", data);
    let go_to_bottom = Self::get_config("uda.taskwarrior-tui.keyconfig.go-to-bottom", data);
    let go_to_top = Self::get_config("uda.taskwarrior-tui.keyconfig.go-to-top", data);
    let down = Self::get_config("uda.taskwarrior-tui.keyconfig.down", data);
    let up = Self::get_config("uda.taskwarrior-tui.keyconfig.up", data);
    let page_down = Self::get_config("uda.taskwarrior-tui.keyconfig.page-down", data);
    let page_up = Self::get_config("uda.taskwarrior-tui.keyconfig.page-up", data);
    let delete = Self::get_config("uda.taskwarrior-tui.keyconfig.delete", data);
    let done = Self::get_config("uda.taskwarrior-tui.keyconfig.done", data);
    let start_stop = Self::get_config("uda.taskwarrior-tui.keyconfig.start-stop", data);
    let quick_tag = Self::get_config("uda.taskwarrior-tui.keyconfig.quick-tag", data);
    let select = Self::get_config("uda.taskwarrior-tui.keyconfig.select", data);
    let select_all = Self::get_config("uda.taskwarrior-tui.keyconfig.select-all", data);
    let undo = Self::get_config("uda.taskwarrior-tui.keyconfig.undo", data);
    let edit = Self::get_config("uda.taskwarrior-tui.keyconfig.edit", data);
    let duplicate = Self::get_config("uda.taskwarrior-tui.keyconfig.duplicate", data);
    let modify = Self::get_config("uda.taskwarrior-tui.keyconfig.modify", data);
    let shell = Self::get_config("uda.taskwarrior-tui.keyconfig.shell", data);
    let log = Self::get_config("uda.taskwarrior-tui.keyconfig.log", data);
    let add = Self::get_config("uda.taskwarrior-tui.keyconfig.add", data);
    let annotate = Self::get_config("uda.taskwarrior-tui.keyconfig.annotate", data);
    let filter = Self::get_config("uda.taskwarrior-tui.keyconfig.filter", data);
    let project_filter = Self::get_config("uda.taskwarrior-tui.keyconfig.project-filter", data);
    let zoom = Self::get_config("uda.taskwarrior-tui.keyconfig.zoom", data);
    let transpose = Self::get_config("uda.taskwarrior-tui.keyconfig.transpose", data);
    let context_menu = Self::get_config("uda.taskwarrior-tui.keyconfig.context-menu", data);
    let report_menu = Self::get_config("uda.taskwarrior-tui.keyconfig.report-menu", data);
    let next_tab = Self::get_config("uda.taskwarrior-tui.keyconfig.next-tab", data);
    let previous_tab = Self::get_config("uda.taskwarrior-tui.keyconfig.previous-tab", data);
    let shortcut0 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut0", data);
    let shortcut1 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut1", data);
    let shortcut2 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut2", data);
    let shortcut3 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut3", data);
    let shortcut4 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut4", data);
    let shortcut5 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut5", data);
    let shortcut6 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut6", data);
    let shortcut7 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut7", data);
    let shortcut8 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut8", data);
    let shortcut9 = Self::get_config("uda.taskwarrior-tui.keyconfig.shortcut9", data);

    self.quit = quit.unwrap_or(self.quit);
    self.refresh = refresh.unwrap_or(self.refresh);
    self.gordon = gordon.unwrap_or(self.gordon);
    self.answer = answer.unwrap_or(self.answer);
    self.sync_issue = sync_issue.unwrap_or(self.sync_issue);
    self.go_to_bottom = go_to_bottom.unwrap_or(self.go_to_bottom);
    self.go_to_top = go_to_top.unwrap_or(self.go_to_top);
    self.down = down.unwrap_or(self.down);
    self.up = up.unwrap_or(self.up);
    self.page_down = page_down.unwrap_or(self.page_down);
    self.page_up = page_up.unwrap_or(self.page_up);
    self.delete = delete.unwrap_or(self.delete);
    self.done = done.unwrap_or(self.done);
    self.start_stop = start_stop.unwrap_or(self.start_stop);
    self.quick_tag = quick_tag.unwrap_or(self.quick_tag);
    self.select = select.unwrap_or(self.select);
    self.select_all = select_all.unwrap_or(self.select_all);
    self.undo = undo.unwrap_or(self.undo);
    self.edit = edit.unwrap_or(self.edit);
    self.duplicate = duplicate.unwrap_or(self.duplicate);
    self.modify = modify.unwrap_or(self.modify);
    self.shell = shell.unwrap_or(self.shell);
    self.log = log.unwrap_or(self.log);
    self.add = add.unwrap_or(self.add);
    self.annotate = annotate.unwrap_or(self.annotate);
    self.filter = filter.unwrap_or(self.filter);
    self.project_filter = project_filter.unwrap_or(self.project_filter);
    self.zoom = zoom.unwrap_or(self.zoom);
    self.transpose = transpose.unwrap_or(self.transpose);
    self.context_menu = context_menu.unwrap_or(self.context_menu);
    self.report_menu = report_menu.unwrap_or(self.report_menu);
    self.next_tab = next_tab.unwrap_or(self.next_tab);
    self.previous_tab = previous_tab.unwrap_or(self.previous_tab);
    self.shortcut0 = shortcut0.unwrap_or(self.shortcut0);
    self.shortcut1 = shortcut1.unwrap_or(self.shortcut1);
    self.shortcut2 = shortcut2.unwrap_or(self.shortcut2);
    self.shortcut3 = shortcut3.unwrap_or(self.shortcut3);
    self.shortcut4 = shortcut4.unwrap_or(self.shortcut4);
    self.shortcut5 = shortcut5.unwrap_or(self.shortcut5);
    self.shortcut6 = shortcut6.unwrap_or(self.shortcut6);
    self.shortcut7 = shortcut7.unwrap_or(self.shortcut7);
    self.shortcut8 = shortcut8.unwrap_or(self.shortcut8);
    self.shortcut9 = shortcut9.unwrap_or(self.shortcut9);

    self.check()
  }

  pub fn check(&self) -> Result<()> {
    let mut elements = vec![
      &self.quit,
      &self.refresh,
      &self.gordon,
      &self.answer,
      &self.sync_issue,
      &self.go_to_bottom,
      &self.go_to_top,
      &self.down,
      &self.up,
      &self.page_down,
      &self.page_up,
      &self.delete,
      &self.done,
      &self.select,
      &self.select_all,
      &self.start_stop,
      &self.quick_tag,
      &self.undo,
      &self.edit,
      &self.duplicate,
      &self.modify,
      &self.shell,
      &self.log,
      &self.add,
      &self.annotate,
      &self.help,
      &self.filter,
      &self.project_filter,
      &self.zoom,
      &self.transpose,
      &self.context_menu,
      &self.report_menu,
      &self.next_tab,
      &self.previous_tab,
    ];
    if elements.iter().filter(|key| ***key == self.answer).count() != 1 || elements.iter().filter(|key| ***key == self.sync_issue).count() != 1 {
      return Err(anyhow!("Duplicate keys found in key config"));
    }
    let l = elements.len();
    elements.dedup();
    if l == elements.len() {
      Ok(())
    } else {
      Err(anyhow!("Duplicate keys found in key config"))
    }
  }

  fn get_config(config: &str, data: &str) -> Option<KeyCode> {
    let alias = config.replace('-', "_");
    for line in data.split('\n') {
      let value = line.strip_prefix(config).or_else(|| line.strip_prefix(&alias));
      if let Some(value) = value {
        let value = value.trim();
        if let Some((prefix, letter)) = value.split_once('+')
          && prefix.eq_ignore_ascii_case("ctrl")
          && letter.len() == 1
          && letter.as_bytes()[0].is_ascii_alphabetic()
        {
          return Some(KeyCode::Ctrl((letter.as_bytes()[0] as char).to_ascii_lowercase()));
        }
        let mut chars = value.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
          return Some(KeyCode::Char(ch));
        }
        error!("Invalid key {} for {}", value, config);
      }
    }
    None
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn default_bindings_leave_tmux_pane_keys_free() {
    let defaults = format!("{:?}", KeyConfig::default());
    for key in ['h', 'j', 'k', 'l'] {
      assert!(!defaults.contains(&format!("Ctrl('{key}')")), "default binding uses Ctrl+{key}");
      for source in [include_str!("app.rs"), include_str!("pane/project.rs")] {
        let production = source.split("#[cfg(test)]").next().unwrap();
        assert!(
          !production.contains(&format!("KeyCode::Ctrl('{key}')")),
          "hardcoded binding uses Ctrl+{key}"
        );
      }
    }
  }

  #[test]
  fn control_key_config_accepts_one_ascii_letter_and_aliases() {
    for value in ["Ctrl+s", "Ctrl+S", "cTrL+S"] {
      let data = format!("uda.taskwarrior-tui.keyconfig.sync-issue {value}\n");
      assert_eq!(KeyConfig::new(&data).unwrap().sync_issue, KeyCode::Ctrl('s'));
    }
    assert_eq!(
      KeyConfig::new("uda.taskwarrior_tui.keyconfig.sync_issue CTRL+S\n").unwrap().sync_issue,
      KeyCode::Ctrl('s')
    );
    for value in ["Ctrl+ss", "Ctrl+1", "Ctrl+", "Ctrl+é"] {
      let data = format!("uda.taskwarrior-tui.keyconfig.sync-issue {value}\n");
      assert_eq!(KeyConfig::new(&data).unwrap().sync_issue, KeyCode::Char('S'));
    }
  }

  #[test]
  fn gordon_key_defaults_to_ctrl_g_and_accepts_custom_character() {
    assert_eq!(KeyConfig::new("").unwrap().sync_issue, KeyCode::Char('S'));
    assert_eq!(
      KeyConfig::new("uda.taskwarrior-tui.keyconfig.sync-issue Q\n").unwrap().sync_issue,
      KeyCode::Char('Q')
    );
    assert!(KeyConfig::new("uda.taskwarrior-tui.keyconfig.sync-issue j\n").is_err());
    assert_eq!(KeyConfig::new("").unwrap().gordon, KeyCode::Ctrl('g'));
    assert_eq!(
      KeyConfig::new("uda.taskwarrior-tui.keyconfig.gordon Q\n").unwrap().gordon,
      KeyCode::Char('Q')
    );
  }

  #[test]
  fn answer_key_defaults_to_ctrl_a_and_accepts_custom_character() {
    assert_eq!(KeyConfig::new("").unwrap().answer, KeyCode::Ctrl('a'));
    assert_eq!(
      KeyConfig::new("uda.taskwarrior-tui.keyconfig.answer Q\n").unwrap().answer,
      KeyCode::Char('Q')
    );
  }

  #[test]
  fn answer_key_rejects_gordon_key() {
    assert!(KeyConfig::new("uda.taskwarrior-tui.keyconfig.answer Ctrl+g\n").is_err());
  }
}
