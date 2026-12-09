import importlib.util
import pathlib
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location('linear_triage', pathlib.Path(__file__).parents[1] / 'scripts/linear_triage.py')
triage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(triage)


class Screen:
    def __init__(self, keys):
        self.keys = iter(keys)
    def erase(self): pass
    def getmaxyx(self): return (30, 120)
    def addnstr(self, *args): pass
    def refresh(self): pass
    def getch(self): return next(self.keys)


class TriageTest(unittest.TestCase):
    def test_picker_checkbox(self):
        people = [{'name': 'Alice', 'id': 'a'}, {'name': 'Bob', 'id': 'b'}]
        with patch.object(triage.curses, 'curs_set'):
            self.assertEqual(triage.picker(Screen([triage.curses.KEY_DOWN, 10]), people), (people[1], False))
            self.assertEqual(triage.picker(Screen([ord(' '), 10]), people), (people[0], True))
            self.assertIsNone(triage.picker(Screen([27]), people))

    def test_missing_todo_never_mutates(self):
        issue = {'id': 'i', 'team': {'id': 't'}}
        with patch.object(triage, 'issue_details', return_value=issue), patch.object(triage, 'todo_state', side_effect=RuntimeError('No Todo')), patch.object(triage, 'graphql') as api:
            with self.assertRaisesRegex(RuntimeError, 'No Todo'):
                triage.assign('ENG-1', {'id': 'u'}, False, 'sync', 'uuid')
            api.assert_not_called()

    def test_assign_verifies_and_handles_draft(self):
        before = {'id': 'i', 'team': {'id': 't'}}
        self_id = 'ee9aac7c-392b-4587-84a4-a250a8711b80'
        after = {'id': 'i', 'state': {'id': 's'}, 'assignee': {'id': self_id}}
        for draft in (False, True):
            with self.subTest(draft=draft), patch.object(triage, 'issue_details', side_effect=[before, after]), patch.object(triage, 'todo_state', return_value={'id': 's'}), patch.object(triage, 'graphql', return_value={'issueUpdate': {'success': True}}), patch.object(triage.subprocess, 'run') as run:
                run.return_value.returncode = 0
                run.return_value.stdout = run.return_value.stderr = ''
                _, warnings = triage.assign('ENG-1', {'id': self_id}, draft, 'sync --task', 'uuid')
                self.assertEqual(bool(warnings), draft)
                run.assert_called_once()

    def test_reassignment_runs_selected_sync(self):
        before = {'id': 'i', 'team': {'id': 't'}}
        after = {'id': 'i', 'state': {'id': 's'}, 'assignee': {'id': 'other'}}
        with patch.object(triage, 'issue_details', side_effect=[before, after]), patch.object(triage, 'todo_state', return_value={'id': 's'}), patch.object(triage, 'graphql', return_value={'issueUpdate': {'success': True}}), patch.object(triage.subprocess, 'run') as run:
            run.return_value.returncode = 0
            run.return_value.stdout = run.return_value.stderr = ''
            _, warnings = triage.assign('ENG-1', {'id': 'other'}, False, 'sync --task', 'uuid')
            self.assertEqual(warnings, [])
            run.assert_called_once()

    def test_details(self):
        issue = {'identifier': 'ENG-1', 'title': 'Broken', 'state': {'name': 'Triage'}, 'assignee': None, 'description': 'Details'}
        output = triage.details_markdown(issue, [{'user': {'name': 'Ada'}, 'body': 'Comment'}])
        for text in ('ENG-1', 'Broken', 'Triage', 'Unassigned', 'Details', 'Ada', 'Comment'):
            self.assertIn(text, output)


if __name__ == '__main__':
    unittest.main()
