#!/usr/bin/env python3
"""Linear Triage interaction for taskwarrior-tui. Uses no third-party packages."""
import curses
import json
import os
import shlex
import subprocess
import sys
import urllib.error
import urllib.request
from pathlib import Path

CONFIG = Path.home() / '.config/taskwarrior-tui/linear-triage.json'
API = 'https://api.linear.app/graphql'
DEFAULT_USERS = [
    {'name': 'Peter', 'id': '3650bb93-95df-49e3-9020-a9b62103f13f'},
    {'name': 'Dmytro', 'id': '6b317f69-28fc-4066-83e6-d20e50d6d3e2'},
    {'name': 'Arnold', 'id': 'ab7bc3dd-1dcc-4b10-8f80-47ade2d8ce03'},
    {'name': 'Caue', 'id': '684b3846-ea9f-40f8-8311-d32b3e349018'},
    {'name': 'Ahmed', 'id': '0db20a16-3c4f-41c4-8712-10e2d73c2e98'},
    {'name': 'Piotr', 'id': 'ee9aac7c-392b-4587-84a4-a250a8711b80'},
]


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
    if draft:
        warnings.append('Slack draft skipped: no verified headless draft-only path is configured.')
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
