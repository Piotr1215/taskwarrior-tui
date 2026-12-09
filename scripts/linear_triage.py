#!/usr/bin/env python3
"""Linear Triage interaction for taskwarrior-tui. Uses no third-party packages."""
import curses
import json
import os
import re
import shlex
import subprocess
import sys
import urllib.error
import urllib.request
import uuid
from pathlib import Path

CONFIG = Path.home() / '.config/taskwarrior-tui/linear-triage.json'
SELF_ID = 'ee9aac7c-392b-4587-84a4-a250a8711b80'
API = 'https://api.linear.app/graphql'
DEFAULT_USERS = [
    {'name': 'Peter', 'id': '3650bb93-95df-49e3-9020-a9b62103f13f', 'slack_id': 'U0BDK8PFC15'},
    {'name': 'Dmytro', 'id': '6b317f69-28fc-4066-83e6-d20e50d6d3e2', 'slack_id': 'U08Q31TEY5U'},
    {'name': 'Arnold', 'id': 'ab7bc3dd-1dcc-4b10-8f80-47ade2d8ce03', 'slack_id': 'U0CP1J92MPA'},
    {'name': 'Caue', 'id': '684b3846-ea9f-40f8-8311-d32b3e349018', 'slack_id': 'U0BL9697PR8'},
    {'name': 'Ahmed', 'id': '0db20a16-3c4f-41c4-8712-10e2d73c2e98', 'slack_id': 'U07B9JUL61H'},
    {'name': 'Piotr', 'id': SELF_ID, 'slack_id': 'U07JL0N3B33'},
]

# The TUI embeds this script with python -c, so the detached process receives
# its program explicitly rather than relying on a source file on disk.
JOB_CODE = r'''
import fcntl, json, os, re, subprocess, sys
from pathlib import Path
data = json.loads(sys.argv[1])
env = os.environ.copy()
env['CLAUDE_CONFIG_DIR'] = env.get('CLAUDE_WORK_CONFIG_DIR') or str(Path.home() / '.claude-work')
env['AGENT_LAUNCH'] = '1'
for key in ('ANTHROPIC_API_KEY', 'ANTHROPIC_AUTH_TOKEN', 'CLAUDECODE'):
    env.pop(key, None)
channel = data['slack_id']
directory = Path(env.get('SLACK_BRIEF_DIR') or Path.home() / '.local/state/gordon/slack-briefs')
directory.mkdir(parents=True, exist_ok=True)
brief = directory / (channel + '-top-' + data['job_id'] + '.md')
lock = directory / (channel + '-triage.lock')
with lock.open('a') as locked:
    fcntl.flock(locked, fcntl.LOCK_EX)
    intent = 'Piotr assigned you ' + data['identifier'] + ' ' + data['title'] + ', please look into it. ' + data['url']
    prompt = ('Research a top-level DM to channel ' + channel + ', thread none. Intent: ' + intent +
              '. Write the brief using the existing helper with filename ' + brief.name + '.')
    cmd = ['claude', '-p', '--agent', 'slack-brief', '--model', 'haiku', '--effort', 'low', '--no-session-persistence', prompt]
    print('Researching recipient and issue', flush=True)
    result = subprocess.run(cmd, env=env, timeout=600)
    if result.returncode or not brief.is_file():
        sys.exit('Brief failed or was not written; draft not attempted')
    prompt = ('Read the research brief at ' + str(brief) + '. Create exactly one Slack draft using '
              'mcp__claude_ai_Slack__slack_send_message_draft for channel_id ' + channel +
              '. The message is one or two short sentences: ' + intent +
              '. Never send a message. Report any tool error and do not claim a draft was created if it failed.')
    cmd = ['claude', '-p', '--model', 'sonnet', '--tools', 'ToolSearch,Read', '--allowedTools',
           'mcp__claude_ai_Slack__slack_send_message_draft', '--permission-mode', 'dontAsk',
           '--no-session-persistence', prompt]
    print('Creating draft', flush=True)
    result = subprocess.run(cmd, env=env, timeout=600)
    if result.returncode:
        sys.exit('Draft command failed')
'''


def queue_draft(issue, user):
    slack_id = user.get('slack_id', '')
    if not re.fullmatch(r'U[A-Z0-9]+', slack_id):
        raise ValueError('No valid Slack user ID is configured for this assignee')
    job_id = uuid.uuid4().hex
    log_dir = Path.home() / '.local/state/taskwarrior-tui/linear-drafts'
    log_dir.mkdir(parents=True, exist_ok=True)
    log_path = log_dir / (job_id + '.log')
    data = {'slack_id': slack_id, 'job_id': job_id, 'identifier': issue['identifier'],
            'title': issue['title'], 'url': issue['url']}
    with os.fdopen(os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), 'w') as log:
        subprocess.Popen([sys.executable, '-c', JOB_CODE, json.dumps(data)], stdin=subprocess.DEVNULL,
                         stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
    return str(log_path)


def graphql(query, variables):
    key = os.environ.get('LINEAR_API_KEY')
    if not key:
        key = subprocess.run(['pass', 'show', 'work/LINEAR_API_KEY'], check=True,
                             capture_output=True, text=True, timeout=15).stdout.splitlines()[0]
    data = json.dumps({'query': query, 'variables': variables}).encode()
    request = urllib.request.Request(API, data=data, headers={'Authorization': key, 'Content-Type': 'application/json'})
    with urllib.request.urlopen(request, timeout=30) as response:
        result = json.load(response)
    if result.get('errors'):
        raise RuntimeError('; '.join(error.get('message', 'Linear error') for error in result['errors']))
    return result['data']


def users():
    if not CONFIG.exists():
        CONFIG.parent.mkdir(parents=True, exist_ok=True)
        try:
            with CONFIG.open('x') as out:
                json.dump({'users': DEFAULT_USERS}, out, indent=2)
                out.write('\n')
        except FileExistsError:
            pass
    result = json.loads(CONFIG.read_text())['users']
    if not result or any(not item.get('name') or not item.get('id') for item in result):
        raise ValueError(f'Invalid users in {CONFIG}')
    return result


def issue_details(identifier):
    issue = graphql('''query($id:String!) { issue(id:$id) { id identifier title url description state { id name } assignee { id name } team { id } } }''', {'id': identifier})['issue']
    if not issue:
        raise RuntimeError(f'Issue {identifier} not found')
    return issue


def comments(issue_id):
    result, cursor = [], None
    seen = set()
    while True:
        page = graphql('''query($id:String!,$cursor:String) { issue(id:$id) { comments(first:50,after:$cursor) { nodes { body createdAt user { name } } pageInfo { hasNextPage endCursor } } } }''', {'id': issue_id, 'cursor': cursor})['issue']['comments']
        result.extend(page['nodes'])
        info = page['pageInfo']
        if not info['hasNextPage']:
            return result
        cursor = info['endCursor']
        if not cursor or cursor in seen:
            raise RuntimeError('Linear comments pagination incomplete')
        seen.add(cursor)


def details_markdown(issue, entries):
    text = f"# {issue['identifier']}: {issue['title']}\n\nState: {issue['state']['name']}\nAssignee: {(issue.get('assignee') or {}).get('name', 'Unassigned')}\n\n{issue.get('description') or '_No description._'}\n\n## Comments\n"
    for entry in entries:
        text += f"\n### {(entry.get('user') or {}).get('name', 'Unknown')} | {entry.get('createdAt', '')}\n\n{entry.get('body') or ''}\n"
    if not entries:
        text += '\n_No comments._\n'
    return text


def todo_state(team_id):
    cursor, seen, states = None, set(), []
    while True:
        team = graphql('''query($id:String!,$cursor:String) { team(id:$id) { states(first:50,after:$cursor) { nodes { id name type } pageInfo { hasNextPage endCursor } } } }''', {'id': team_id, 'cursor': cursor})['team']
        if not team:
            raise RuntimeError('Team not found')
        page = team['states']
        states.extend(s for s in page['nodes'] if s['name'].lower().replace(' ', '') == 'todo' and s['type'] == 'unstarted')
        if not page['pageInfo']['hasNextPage']:
            break
        cursor = page['pageInfo']['endCursor']
        if not cursor or cursor in seen:
            raise RuntimeError('Linear state pagination incomplete')
        seen.add(cursor)
    if len(states) != 1:
        raise RuntimeError('Could not find a unique Todo state for this team')
    return states[0]


def assign(identifier, user, draft, sync_command, task_uuid):
    issue = issue_details(identifier)
    state = todo_state(issue['team']['id'])
    result = graphql('''mutation($id:String!,$input:IssueUpdateInput!) { issueUpdate(id:$id,input:$input) { success } }''', {'id': issue['id'], 'input': {'assigneeId': user['id'], 'stateId': state['id']}})
    if not result['issueUpdate']['success']:
        raise RuntimeError('Linear did not confirm the update')
    actual = issue_details(issue['id'])
    if actual['state']['id'] != state['id'] or (actual.get('assignee') or {}).get('id') != user['id']:
        raise RuntimeError('Linear readback did not match the requested assignment and state')
    warnings = []
    if draft and user['id'] != SELF_ID:
        try:
            warnings.append('Slack draft queued; log: ' + queue_draft(actual, user))
        except (OSError, ValueError, KeyError) as error:
            warnings.append('Slack draft could not be queued: ' + str(error))
    try:
        argv = shlex.split(sync_command)
        if not argv:
            raise ValueError('sync command is empty')
        sync = subprocess.run(argv + [task_uuid], capture_output=True, text=True, timeout=120)
        if sync.returncode or 'Skipping Linear sync: another sync is running' in sync.stdout + sync.stderr:
            warnings.append('Sync did not complete; refresh the issue again.')
    except (OSError, ValueError, subprocess.TimeoutExpired):
        warnings.append('Sync failed; refresh the issue again.')
    return actual, warnings


def picker(screen, entries):
    selected, draft = 0, False
    curses.curs_set(0)
    while True:
        screen.erase()
        rows = ['Assign Linear issue (Up/Down, Space: draft, Enter: assign, Esc: cancel)', '']
        rows += [('> ' if i == selected else '  ') + entry['name'] for i, entry in enumerate(entries)]
        rows += ['', f"[{'x' if draft else ' '}] Draft a Slack message"]
        height, width = screen.getmaxyx()
        for y, line in enumerate(rows[:max(0, height - 1)]):
            screen.addnstr(y, 0, line, max(0, width - 1))
        screen.refresh()
        key = screen.getch()
        if key in (27, ord('q')):
            return None
        if key in (curses.KEY_UP, ord('k')):
            selected = (selected - 1) % len(entries)
        elif key in (curses.KEY_DOWN, ord('j')):
            selected = (selected + 1) % len(entries)
        elif key == ord(' '):
            draft = not draft
        elif key in (10, 13, curses.KEY_ENTER):
            return entries[selected], draft


def main():
    action, identifier, task_uuid, sync_command = sys.argv[1:]
    if action == 'details':
        issue = issue_details(identifier)
        content = details_markdown(issue, comments(issue['id']))
        pager = shlex.split(os.environ.get('PAGER', 'less -R'))
        subprocess.run(pager, input=content, text=True, check=True)
    elif action == 'assign':
        choice = curses.wrapper(picker, users())
        if choice:
            issue, warnings = assign(identifier, *choice, sync_command, task_uuid)
            print(f"Assigned {issue['identifier']} to {issue['assignee']['name']}; state: {issue['state']['name']}.")
            for warning in warnings:
                print(warning)
            input('Press Enter to return to the TUI. ')


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(f'Linear Triage: {error}', file=sys.stderr)
        if sys.stdin.isatty():
            input('Press Enter to return to the TUI. ')
        sys.exit(1)
