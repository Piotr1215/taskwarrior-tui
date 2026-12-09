import importlib.util
import json
import os
import pathlib
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

spec = importlib.util.spec_from_file_location('linear_triage', pathlib.Path(__file__).parents[1] / 'scripts/linear_triage.py')
triage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(triage)

SELF_ID = triage.SELF_ID
PEOPLE = [{'name': 'Alice', 'id': 'a', 'slack_id': 'UA1'}, {'name': 'Bob', 'id': 'b', 'slack_id': 'UB2'}]


class Screen:
    def __init__(self, keys):
        self.keys = iter(keys)
        self.lines = []

    def erase(self): self.lines = []
    def getmaxyx(self): return (30, 120)
    def addnstr(self, y, x, text, width): self.lines.append(text)
    def refresh(self): pass
    def getch(self): return next(self.keys)
    def get_wch(self): return next(self.keys)


def stream(*events):
    return '\n'.join(json.dumps(event) for event in events)


DRAFT_USE = {'type': 'assistant', 'message': {'content': [
    {'type': 'tool_use', 'id': 't1', 'name': 'mcp__claude_ai_Slack__slack_send_message_draft'}]}}


def draft_result(error):
    return {'type': 'user', 'message': {'content': [{'type': 'tool_result', 'tool_use_id': 't1', 'is_error': error}]}}


class PickerTest(unittest.TestCase):
    def pick(self, keys, label='ENG-1: Broken'):
        screen = Screen(keys)
        with patch.object(triage.curses, 'curs_set'):
            return triage.picker(screen, PEOPLE, label), screen

    def test_digits_pick_at_once(self):
        self.assertEqual(self.pick([ord('2')])[0], (PEOPLE[1], False))
        self.assertEqual(self.pick([ord(' '), ord('1')])[0], (PEOPLE[0], True))

    def test_digit_beyond_the_list_is_ignored(self):
        self.assertEqual(self.pick([ord('9'), 10])[0], (PEOPLE[0], False))

    def test_moves_toggles_and_cancels(self):
        self.assertEqual(self.pick([triage.curses.KEY_DOWN, 10])[0], (PEOPLE[1], False))
        self.assertEqual(self.pick([ord('j'), ord('k'), ord(' '), 13])[0], (PEOPLE[0], True))
        self.assertIsNone(self.pick([27])[0])
        self.assertIsNone(self.pick([ord('q')])[0])

    def test_shows_issue_and_numbers(self):
        _, screen = self.pick([27])
        self.assertEqual(screen.lines[0], 'Assign ENG-1: Broken')
        self.assertIn('> 1  Alice', screen.lines)
        self.assertIn('  2  Bob', screen.lines)


class AssignTest(unittest.TestCase):
    before = {'id': 'i', 'team': {'id': 't'}}

    def run_assign(self, user, draft, after=None, queue=None):
        after = after or [{'id': 'i', 'identifier': 'ENG-1', 'state': {'id': 's'}, 'assignee': {'id': user['id']}}]
        with patch.object(triage, 'issue_details', side_effect=[self.before, *after]), \
                patch.object(triage, 'todo_state', return_value={'id': 's', 'name': 'Todo'}), \
                patch.object(triage, 'graphql', return_value={'issueUpdate': {'success': True}}) as api, \
                patch.object(triage.time, 'sleep'), \
                patch.object(triage, 'queue_draft', **(queue or {'return_value': '/tmp/job.log'})) as queued:
            result = triage.assign('ENG-1', user, draft)
        return result, api, queued

    def test_missing_todo_never_mutates(self):
        with patch.object(triage, 'issue_details', return_value=self.before), \
                patch.object(triage, 'todo_state', side_effect=RuntimeError('No Todo')), \
                patch.object(triage, 'graphql') as api:
            with self.assertRaisesRegex(RuntimeError, 'No Todo'):
                triage.assign('ENG-1', PEOPLE[0], False)
            api.assert_not_called()

    def test_sets_assignee_and_todo(self):
        (_, note, warnings), api, queued = self.run_assign(PEOPLE[1], False)
        self.assertEqual(api.call_args.args[1], {'id': 'i', 'input': {'assigneeId': 'b', 'stateId': 's'}})
        self.assertEqual((note, warnings), ('', []))
        queued.assert_not_called()

    def test_readback_mismatch_raises_before_draft(self):
        wrong = {'id': 'i', 'state': {'id': 's', 'name': 'Todo'}, 'assignee': {'id': 'a', 'name': 'Alice'}}
        with patch.object(triage, 'queue_draft') as queued:
            with self.assertRaisesRegex(RuntimeError, 'readback did not match .*: assignee is Alice'):
                self.run_assign(PEOPLE[1], True, after=[wrong] * (len(triage.READBACK_DELAYS) + 1))
        queued.assert_not_called()

    def test_stale_readback_is_read_again(self):
        stale = {'id': 'i', 'state': {'id': 'triage', 'name': 'Triage'}, 'assignee': None}
        fresh = {'id': 'i', 'identifier': 'ENG-1', 'state': {'id': 's'}, 'assignee': {'id': 'b'}}
        (issue, note, _), api, queued = self.run_assign(PEOPLE[1], True, after=[stale, stale, fresh])
        self.assertIs(issue, fresh)
        self.assertEqual(note, 'draft queued')
        api.assert_called_once()
        queued.assert_called_once_with(fresh, PEOPLE[1])

    def test_draft_queued_only_for_others(self):
        (_, note, warnings), _, queued = self.run_assign(PEOPLE[1], True)
        self.assertEqual((note, warnings), ('draft queued', []))
        queued.assert_called_once()
        (_, note, _), _, queued = self.run_assign({'name': 'Piotr', 'id': SELF_ID, 'slack_id': 'U1'}, True)
        self.assertEqual(note, 'no draft to yourself')
        queued.assert_not_called()

    def test_queue_failure_is_a_warning(self):
        (_, note, warnings), _, _ = self.run_assign(PEOPLE[1], True, queue={'side_effect': ValueError('no slack id')})
        self.assertEqual(note, '')
        self.assertEqual(warnings, ['Slack draft could not be queued: no slack id'])


class StateTest(unittest.TestCase):
    def states(self, nodes):
        return {'team': {'states': {'nodes': nodes, 'pageInfo': {'hasNextPage': False, 'endCursor': None}}}}

    def test_picks_exact_name_and_type(self):
        nodes = [{'id': 'pb', 'name': 'Product Backlog', 'type': 'backlog'}, {'id': 'b', 'name': 'Backlog', 'type': 'backlog'},
                 {'id': 'c', 'name': 'Canceled', 'type': 'canceled'}, {'id': 'a', 'name': 'Archived', 'type': 'canceled'}]
        with patch.object(triage, 'graphql', return_value=self.states(nodes)):
            self.assertEqual(triage.team_state('t', 'Backlog', 'backlog')['id'], 'b')
            self.assertEqual(triage.team_state('t', 'Canceled', 'canceled')['id'], 'c')
            with self.assertRaisesRegex(RuntimeError, 'unique Todo'):
                triage.todo_state('t')

    def test_ambiguous_state_raises(self):
        nodes = [{'id': '1', 'name': 'Backlog', 'type': 'backlog'}, {'id': '2', 'name': 'back log', 'type': 'backlog'}]
        with patch.object(triage, 'graphql', return_value=self.states(nodes)):
            with self.assertRaisesRegex(RuntimeError, 'unique Backlog'):
                triage.team_state('t', 'Backlog', 'backlog')


class AcceptDeclineTest(unittest.TestCase):
    before = {'id': 'i', 'team': {'id': 't'}}

    def run_action(self, call, state, readbacks=None, comment=None):
        after = {'id': 'i', 'identifier': 'ENG-1', 'state': {'id': state['id'], 'name': state['name']}, 'assignee': {'id': 'x'}}
        replies = [{'issueUpdate': {'success': True}}, comment or {'commentCreate': {'success': True}}]
        with patch.object(triage, 'issue_details', side_effect=[self.before, *(readbacks or [after])]), \
                patch.object(triage, 'team_state', return_value=state) as lookup, \
                patch.object(triage, 'graphql', side_effect=replies) as api, \
                patch.object(triage.time, 'sleep') as slept:
            try:
                result = call()
            finally:
                self.slept = [entry.args[0] for entry in slept.call_args_list]
        return result, lookup, api

    def test_accept_moves_to_backlog_keeping_assignee(self):
        issue, lookup, api = self.run_action(lambda: triage.accept('ENG-1'), {'id': 'b', 'name': 'Backlog'})
        lookup.assert_called_once_with('t', 'Backlog', 'backlog')
        self.assertEqual(api.call_args.args[1], {'id': 'i', 'input': {'stateId': 'b'}})
        self.assertEqual(issue['state']['name'], 'Backlog')

    def test_accept_readback_mismatch_raises_after_every_retry(self):
        stale = {'id': 'i', 'identifier': 'ENG-1', 'state': {'id': 'triage', 'name': 'Triage'}}
        before = dict(self.before, identifier='ENG-1')
        with patch.object(self, 'before', before), \
                self.assertRaisesRegex(RuntimeError, 'readback did not match the requested change to ENG-1: state is Triage, not Backlog'):
            self.run_action(lambda: triage.accept('ENG-1'), {'id': 'b', 'name': 'Backlog'},
                            readbacks=[stale] * (len(triage.READBACK_DELAYS) + 1))
        self.assertEqual(self.slept, list(triage.READBACK_DELAYS))

    def test_accept_waits_out_a_stale_readback(self):
        # DEVOPS-2157, 9 Dec 2026: Linear recorded Triage to Backlog, but the read
        # straight after the write still showed Triage.
        stale = {'id': 'i', 'identifier': 'ENG-1', 'state': {'id': 'triage', 'name': 'Triage'}}
        fresh = {'id': 'i', 'identifier': 'ENG-1', 'state': {'id': 'b', 'name': 'Backlog'}}
        (issue, _, api) = self.run_action(lambda: triage.accept('ENG-1'), {'id': 'b', 'name': 'Backlog'}, readbacks=[stale, fresh])
        self.assertIs(issue, fresh)
        self.assertEqual(self.slept, [triage.READBACK_DELAYS[0]])
        self.assertEqual(api.call_count, 1)

    def test_decline_cancels_then_comments(self):
        (issue, warnings), lookup, api = self.run_action(lambda: triage.decline('ENG-1', 'duplicate of ENG-2'), {'id': 'c', 'name': 'Canceled'})
        lookup.assert_called_once_with('t', 'Canceled', 'canceled')
        update, comment = api.call_args_list
        self.assertEqual(update.args[1], {'id': 'i', 'input': {'stateId': 'c'}})
        self.assertEqual(comment.args[1], {'input': {'issueId': 'i', 'body': 'duplicate of ENG-2'}})
        self.assertEqual((issue['state']['name'], warnings), ('Canceled', []))

    def test_decline_without_reason_posts_nothing(self):
        (_, warnings), _, api = self.run_action(lambda: triage.decline('ENG-1', ''), {'id': 'c', 'name': 'Canceled'})
        self.assertEqual(api.call_count, 1)
        self.assertEqual(warnings, [])

    def test_failed_comment_is_a_warning(self):
        (_, warnings), _, _ = self.run_action(lambda: triage.decline('ENG-1', 'why'), {'id': 'c', 'name': 'Canceled'},
                                              comment={'commentCreate': {'success': False}})
        self.assertEqual(warnings, ['The decline reason was not posted: Linear did not confirm the comment'])


class ReasonPromptTest(unittest.TestCase):
    def prompt(self, keys):
        screen = Screen(keys)
        with patch.object(triage.curses, 'curs_set'):
            return triage.reason_prompt(screen, 'ENG-1: Broken'), screen

    def test_types_edits_and_submits(self):
        result, screen = self.prompt(['d', 'u', 'p', 'x', triage.curses.KEY_BACKSPACE, ' ', '\n'])
        self.assertEqual(result, 'dup')
        self.assertEqual(screen.lines[0], 'Decline ENG-1: Broken')

    def test_enter_alone_declines_without_reason(self):
        self.assertEqual(self.prompt([10])[0], '')

    def test_escape_cancels(self):
        self.assertIsNone(self.prompt(['a', '\x1b'])[0])


class MainTest(unittest.TestCase):
    def test_assign_writes_outcome_line(self):
        issue = {'identifier': 'ENG-1', 'assignee': {'name': 'Bob Builder'}, 'state': {'name': 'Todo'}}
        with tempfile.TemporaryDirectory() as folder:
            outcome = pathlib.Path(folder) / 'outcome'
            with patch.object(triage.curses, 'wrapper', return_value=(PEOPLE[1], True)) as wrapper, \
                    patch.object(triage, 'users', return_value=PEOPLE), \
                    patch.object(triage, 'assign', return_value=(issue, 'draft queued', [])), \
                    patch('builtins.input') as wait:
                triage.main(['assign', 'ENG-1', str(outcome), 'Broken'])
            self.assertEqual(wrapper.call_args.args[2], 'ENG-1: Broken')
            self.assertEqual(outcome.read_text(), 'ENG-1 → Bob, draft queued\n')
            wait.assert_not_called()

    def test_warnings_wait_for_enter(self):
        issue = {'identifier': 'ENG-1', 'assignee': {'name': 'Bob'}, 'state': {'name': 'Todo'}}
        with tempfile.TemporaryDirectory() as folder:
            outcome = pathlib.Path(folder) / 'outcome'
            with patch.object(triage.curses, 'wrapper', return_value=(PEOPLE[1], True)), \
                    patch.object(triage, 'users', return_value=PEOPLE), \
                    patch.object(triage, 'assign', return_value=(issue, '', ['Slack draft could not be queued: x'])), \
                    patch('builtins.input') as wait, patch('builtins.print'):
                triage.main(['assign', 'ENG-1', str(outcome)])
            self.assertEqual(outcome.read_text(), 'ENG-1 → Bob\n')
            wait.assert_called_once()

    def test_cancel_writes_nothing(self):
        with tempfile.TemporaryDirectory() as folder:
            outcome = pathlib.Path(folder) / 'outcome'
            with patch.object(triage.curses, 'wrapper', return_value=None), \
                    patch.object(triage, 'users', return_value=PEOPLE), patch.object(triage, 'assign') as assign:
                triage.main(['assign', 'ENG-1', str(outcome)])
            assign.assert_not_called()
            self.assertFalse(outcome.exists())

    def test_accept_and_decline_write_outcome(self):
        issue = {'identifier': 'ENG-1', 'state': {'name': 'Backlog'}}
        with tempfile.TemporaryDirectory() as folder:
            outcome = pathlib.Path(folder) / 'outcome'
            with patch.object(triage, 'accept', return_value=issue), patch('builtins.print'):
                triage.main(['accept', 'ENG-1', str(outcome), 'Broken'])
            self.assertEqual(outcome.read_text(), 'ENG-1 → Backlog\n')
            outcome.unlink()
            declined = {'identifier': 'ENG-1', 'state': {'name': 'Canceled'}}
            with patch.object(triage.curses, 'wrapper', return_value='not ours') as wrapper, \
                    patch.object(triage, 'decline', return_value=(declined, [])) as decline, patch('builtins.print'):
                triage.main(['decline', 'ENG-1', str(outcome), 'Broken'])
            self.assertEqual(wrapper.call_args.args[:2], (triage.reason_prompt, 'ENG-1: Broken'))
            decline.assert_called_once_with('ENG-1', 'not ours')
            self.assertEqual(outcome.read_text(), 'ENG-1 → Canceled\n')

    def test_cancelled_decline_changes_nothing(self):
        with tempfile.TemporaryDirectory() as folder:
            outcome = pathlib.Path(folder) / 'outcome'
            with patch.object(triage.curses, 'wrapper', return_value=None), patch.object(triage, 'decline') as decline:
                triage.main(['decline', 'ENG-1', str(outcome)])
            decline.assert_not_called()
            self.assertFalse(outcome.exists())

    def test_usage(self):
        for argv in ([], ['assign', 'ENG-1'], ['accept', 'ENG-1'], ['decline', 'ENG-1'], ['other', 'ENG-1']):
            with self.assertRaisesRegex(ValueError, 'usage'):
                triage.main(argv)


class DetailsTest(unittest.TestCase):
    issue = {'identifier': 'ENG-1', 'title': 'Broken', 'url': 'https://linear.app/x/issue/ENG-1',
             'state': {'name': 'Triage'}, 'assignee': None, 'description': 'Details', 'priorityLabel': 'High',
             'createdAt': '2026-12-04T10:49:13.000Z', 'creator': {'name': 'Ada'}, 'team': {'key': 'ENG'},
             'project': None, 'labels': {'nodes': [{'name': 'bug'}, {'name': 'ci'}]}}

    def test_markdown_has_facts_description_and_comments(self):
        entries = [{'user': {'name': 'Ada'}, 'body': 'First', 'createdAt': '2026-12-05T08:00:00Z'},
                   {'user': None, 'body': 'Reply', 'createdAt': '2026-12-06T09:30:00Z', 'parent': {'id': 'c1'}}]
        output = triage.details_markdown(self.issue, entries)
        for text in ('# ENG-1: Broken', '**State:** Triage', '**Assignee:** Unassigned', '**Priority:** High',
                     '**Team:** ENG', '**Project:** none', '**Labels:** bug, ci', '**Created:** 2026-12-04 10:49 by Ada',
                     '**Link:** https://linear.app/x/issue/ENG-1', 'Details', '## Comments (2)',
                     '### Ada | 2026-12-05 08:00', '### Unknown | 2026-12-06 09:30 (reply)'):
            self.assertIn(text, output)
        self.assertLess(output.index('First'), output.index('Reply'))

    def test_empty_issue_placeholders(self):
        output = triage.details_markdown({'identifier': 'ENG-2', 'title': 'Empty', 'state': {'name': 'Triage'}}, [])
        self.assertIn('_No description._', output)
        self.assertIn('_No comments._', output)

    def test_comments_sorted_oldest_first(self):
        page = {'issue': {'comments': {'nodes': [{'body': 'new', 'createdAt': '2026-12-02'},
                                                 {'body': 'old', 'createdAt': '2026-12-01'}],
                                       'pageInfo': {'hasNextPage': False, 'endCursor': None}}}}
        with patch.object(triage, 'graphql', return_value=page):
            self.assertEqual([entry['body'] for entry in triage.comments('i')], ['old', 'new'])

    def test_save_details(self):
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ, {'XDG_STATE_HOME': folder}):
            path = triage.save_details('ENG-1', '# hi\n')
            self.assertEqual(path, pathlib.Path(folder) / 'taskwarrior-tui/linear-details/ENG-1.md')
            self.assertEqual(path.read_text(), '# hi\n')
            with self.assertRaises(ValueError):
                triage.save_details('../x', '')

    def show(self, glow_result, size=(200, 40), env=None):
        with patch.object(triage.shutil, 'which', return_value='/bin/glow'), \
                patch.object(triage.sys.stdout, 'isatty', return_value=True), \
                patch.object(triage.shutil, 'get_terminal_size', return_value=os.terminal_size(size)), \
                patch.dict(os.environ, {'PAGER': 'more', 'GLAMOUR_STYLE': '', **(env or {})}), \
                patch.object(triage.subprocess, 'run', side_effect=[glow_result, Mock()]) as run:
            triage.show(pathlib.Path('/tmp/ENG-1.md'))
        return run.call_args_list

    def test_show_renders_with_glow_through_less(self):
        render, page = self.show(Mock(returncode=0, stdout='\x1b[1mENG-1\x1b[0m\n'))
        self.assertEqual(render.args[0], ['/bin/glow', '-s', 'dark', '-w', '120', '/tmp/ENG-1.md'])
        self.assertEqual(render.kwargs['env']['CLICOLOR_FORCE'], '1')
        self.assertEqual(page.args[0], ['less', '-R'])
        self.assertEqual(page.kwargs['input'], '\x1b[1mENG-1\x1b[0m\n')
        render, _ = self.show(Mock(returncode=0, stdout='x'), size=(80, 30), env={'GLAMOUR_STYLE': 'light'})
        self.assertEqual(render.args[0][1:5], ['-s', 'light', '-w', '78'])

    def test_show_falls_back_to_pager(self):
        _, page = self.show(Mock(returncode=1, stdout=''))
        self.assertEqual(page.args[0], ['more', '/tmp/ENG-1.md'])
        with patch.object(triage.shutil, 'which', return_value=None), patch.dict(os.environ, {'PAGER': 'more'}), \
                patch.object(triage.subprocess, 'run') as run:
            triage.show(pathlib.Path('/tmp/ENG-1.md'))
        self.assertEqual(run.call_args.args[0], ['more', '/tmp/ENG-1.md'])


class DraftJobTest(unittest.TestCase):
    issue = {'identifier': 'ENG-1', 'title': 'Broken', 'url': 'https://linear.app/x/issue/ENG-1'}

    def test_queue_starts_detached_job(self):
        with tempfile.TemporaryDirectory() as folder, patch.object(triage.Path, 'home', return_value=pathlib.Path(folder)), \
                patch.object(triage.subprocess, 'Popen') as popen:
            path = triage.queue_draft(self.issue, PEOPLE[1])
        args = popen.call_args.args[0]
        self.assertEqual(args[:3], [sys.executable, '-c', triage.JOB_CODE])
        data = json.loads(args[3])
        self.assertEqual((data['slack_id'], data['name'], data['log']), ('UB2', 'Bob', path))
        self.assertTrue(popen.call_args.kwargs['start_new_session'])
        with self.assertRaisesRegex(ValueError, 'Slack user ID'):
            triage.queue_draft(self.issue, {'name': 'X', 'id': 'x', 'slack_id': 'nope'})

    def run_job(self, brief_ok, draft_stream, returncode=0):
        """Run JOB_CODE with stubbed claude calls; return (claude calls, notify calls, exit code)."""
        calls, notes = [], []
        with tempfile.TemporaryDirectory() as folder:
            data = {'slack_id': 'UB2', 'job_id': 'j1', 'name': 'Bob', 'log': '/tmp/j1.log', **self.issue}

            def run(cmd, **kwargs):
                if cmd[0] == 'notify-send':
                    notes.append(cmd)
                    return Mock(returncode=0)
                calls.append((cmd, kwargs))
                if len(calls) == 1:
                    if brief_ok:
                        (pathlib.Path(folder) / 'UB2-top-j1.md').write_text('brief')
                    return Mock(returncode=0)
                return Mock(returncode=returncode, stdout=draft_stream, stderr='')

            env = {'SLACK_BRIEF_DIR': folder, 'ANTHROPIC_API_KEY': 'redacted', 'CLAUDECODE': '1'}
            with patch.dict(os.environ, env), patch.object(sys, 'argv', ['-c', json.dumps(data)]), \
                    patch.object(triage.subprocess, 'run', side_effect=run), patch('builtins.print'):
                try:
                    exec(triage.JOB_CODE, {})
                    code = 0
                except SystemExit as stop:
                    code = stop.code
        return calls, notes, code

    def test_success_needs_a_confirmed_draft(self):
        calls, notes, code = self.run_job(True, stream(DRAFT_USE, draft_result(False)))
        self.assertEqual(code, 0)
        brief, draft = calls
        self.assertEqual(brief[0][:9], ['claude', '-p', '--agent', 'slack-brief', '--model', 'haiku', '--effort', 'low', '--no-session-persistence'])
        self.assertNotIn('ANTHROPIC_API_KEY', brief[1]['env'])
        self.assertNotIn('CLAUDECODE', brief[1]['env'])
        self.assertEqual(draft[0][:14], ['claude', '-p', '--model', 'sonnet', '--tools', 'ToolSearch,Read', '--allowedTools',
                                         'mcp__claude_ai_Slack__slack_send_message_draft', '--permission-mode', 'dontAsk',
                                         '--output-format', 'stream-json', '--verbose', '--no-session-persistence'])
        self.assertIn('I assigned you ENG-1 (Broken), can you take a look? https://linear.app/x/issue/ENG-1', draft[0][-1])
        self.assertEqual(notes[0][-2:], ['Slack draft ready for Bob', 'ENG-1 Broken'])

    def test_failed_brief_skips_draft_and_notifies(self):
        calls, notes, code = self.run_job(False, '')
        self.assertEqual((len(calls), code), (1, 1))
        self.assertIn('critical', notes[0])
        self.assertIn('/tmp/j1.log', notes[0][-1])

    def test_unconfirmed_or_failed_draft_is_a_failure(self):
        for draft_stream, returncode in ((stream(DRAFT_USE, draft_result(True)), 0), ('{"type":"result"}', 0),
                                         (stream(DRAFT_USE, draft_result(False)), 1), ('not json', 0)):
            with self.subTest(draft_stream=draft_stream, returncode=returncode):
                calls, notes, code = self.run_job(True, draft_stream, returncode)
                self.assertEqual((len(calls), code), (2, 1))
                self.assertEqual(notes[0][-2], 'Slack draft failed for Bob')


class UsersTest(unittest.TestCase):
    def test_rejects_too_many_or_incomplete(self):
        with tempfile.TemporaryDirectory() as folder:
            config = pathlib.Path(folder) / 'linear-triage.json'
            with patch.object(triage, 'CONFIG', config):
                for people in ([{'name': str(i), 'id': str(i)} for i in range(10)], [{'name': 'x'}], []):
                    config.write_text(json.dumps({'users': people}))
                    with self.assertRaises(ValueError):
                        triage.users()
                config.unlink()
                self.assertEqual([user['name'] for user in triage.users()], [user['name'] for user in triage.DEFAULT_USERS])


if __name__ == '__main__':
    unittest.main()
