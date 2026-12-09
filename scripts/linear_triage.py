#!/usr/bin/env python3
"""Linear Triage interaction for taskwarrior-tui. Uses no third-party packages.

  linear_triage.py assign|accept|decline <issue> <result-file> [<title>]
  linear_triage.py details <issue>

assign shows a picker of the configured people, moves the issue to its team's
Todo state with the chosen assignee, reads it back, and optionally queues a
Slack draft. accept moves the issue to its team's Backlog, as Linear's Accept
does. decline asks for an optional reason, moves the issue to Canceled and posts
the reason as a comment, as Linear's Decline does. Each writes a one-line
outcome to <result-file>; the TUI then syncs the task in the background, so the
row leaves the Triage view.

details saves the live issue, its metadata and its comments as Markdown and
shows the file rendered by glow, or in the pager when glow is missing.
"""
import curses
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import time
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
ISSUE_FIELDS = '''id identifier title url description priorityLabel createdAt creator { name }
  state { id name } assignee { id name } team { id key name } project { name } labels { nodes { name } }'''
# Seconds between readbacks of a confirmed write, about 7.5 seconds in all.
READBACK_DELAYS = (0.5, 1, 2, 4)

# The TUI embeds this script with python -c, so the detached process receives
# its program explicitly rather than relying on a source file on disk.
JOB_CODE = r'''
import fcntl, json, os, subprocess, sys
from pathlib import Path


def notify(summary, body, urgency='normal'):
    try:
        subprocess.run(['notify-send', '-a', 'taskwarrior-tui', '-u', urgency, summary, body], timeout=10)
    except Exception:
        pass


def drafted(stream):
    """True when the stream-json output shows the draft tool returning without an error."""
    calls, ok = set(), False
    for line in stream.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        content = (event.get('message') or {}).get('content') if isinstance(event, dict) else None
        for part in content if isinstance(content, list) else []:
            if not isinstance(part, dict):
                continue
            if part.get('type') == 'tool_use' and str(part.get('name', '')).endswith('slack_send_message_draft'):
                calls.add(part.get('id'))
            elif part.get('type') == 'tool_result' and part.get('tool_use_id') in calls and not part.get('is_error'):
                ok = True
    return ok


def run(data):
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
    text = ('I assigned you ' + data['identifier'] + ' (' + data['title'] + '), can you take a look? ' + data['url'])
    with lock.open('a') as locked:
        fcntl.flock(locked, fcntl.LOCK_EX)
        prompt = ('Research a top-level DM to channel ' + channel + ' (' + data['name'] + '), thread none. Intent: '
                  'Piotr assigned ' + data['name'] + ' the Linear issue ' + data['identifier'] + ' ' + data['title'] +
                  ' and asks them to look into it. Planned text: "' + text + '". Write the brief with the existing '
                  'helper using filename ' + brief.name + '.')
        cmd = ['claude', '-p', '--agent', 'slack-brief', '--model', 'haiku', '--effort', 'low',
               '--no-session-persistence', prompt]
        print('Researching recipient and issue', flush=True)
        result = subprocess.run(cmd, env=env, timeout=600)
        if result.returncode or not brief.is_file():
            raise RuntimeError('the research brief failed or was not written, so no draft was attempted')
        prompt = ('Read the research brief at ' + str(brief) + '. Then load mcp__claude_ai_Slack__slack_send_message_draft '
                  'with ToolSearch and save exactly one draft to channel_id ' + channel + ', no thread, with this text: "' +
                  text + '". Keep the text as written unless the brief shows that one short extra clause is needed. '
                  'Write as Piotr in the first person, no greeting, at most two sentences, no em dashes. '
                  'Never send a message. Report any tool error and do not claim a draft exists if the tool failed.')
        cmd = ['claude', '-p', '--model', 'sonnet', '--tools', 'ToolSearch,Read', '--allowedTools',
               'mcp__claude_ai_Slack__slack_send_message_draft', '--permission-mode', 'dontAsk',
               '--output-format', 'stream-json', '--verbose', '--no-session-persistence', prompt]
        print('Creating draft', flush=True)
        result = subprocess.run(cmd, env=env, timeout=600, capture_output=True, text=True)
        print(result.stdout, result.stderr, sep='\n', flush=True)
        if result.returncode or not drafted(result.stdout):
            raise RuntimeError('the Slack draft tool did not confirm a draft')
    print('Draft created', flush=True)
    notify('Slack draft ready for ' + data['name'], data['identifier'] + ' ' + data['title'])


data = json.loads(sys.argv[1])
try:
    run(data)
except Exception as error:
    print('Draft failed: ' + str(error), flush=True)
    notify('Slack draft failed for ' + data['name'], data['identifier'] + ': ' + str(error) + '. Log: ' + data['log'], 'critical')
    sys.exit(1)
'''


def queue_draft(issue, user):
    slack_id = user.get('slack_id', '')
    if not re.fullmatch(r'U[A-Z0-9]+', slack_id):
        raise ValueError('No valid Slack user ID is configured for this assignee')
    job_id = uuid.uuid4().hex
    log_dir = Path.home() / '.local/state/taskwarrior-tui/linear-drafts'
    log_dir.mkdir(parents=True, exist_ok=True)
    log_path = log_dir / (job_id + '.log')
    data = {'slack_id': slack_id, 'job_id': job_id, 'name': user['name'], 'identifier': issue['identifier'],
            'title': issue['title'], 'url': issue['url'], 'log': str(log_path)}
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
    if not result or len(result) > 9 or any(not item.get('name') or not item.get('id') for item in result):
        raise ValueError(f'Expected one to nine users with a name and id in {CONFIG}')
    return result


def issue_details(identifier):
    issue = graphql('query($id:String!) { issue(id:$id) { ' + ISSUE_FIELDS + ' } }', {'id': identifier})['issue']
    if not issue:
        raise RuntimeError(f'Issue {identifier} not found')
    return issue


def comments(issue_id):
    result, cursor = [], None
    seen = set()
    while True:
        page = graphql('''query($id:String!,$cursor:String) { issue(id:$id) { comments(first:50,after:$cursor) { nodes { body createdAt parent { id } user { name } } pageInfo { hasNextPage endCursor } } } }''', {'id': issue_id, 'cursor': cursor})['issue']['comments']
        result.extend(page['nodes'])
        info = page['pageInfo']
        if not info['hasNextPage']:
            return sorted(result, key=lambda entry: entry.get('createdAt') or '')
        cursor = info['endCursor']
        if not cursor or cursor in seen:
            raise RuntimeError('Linear comments pagination incomplete')
        seen.add(cursor)


def stamp(value):
    """2026-12-04T10:49:13.000Z as 2026-12-04 10:49."""
    return (value or '')[:16].replace('T', ' ')


def details_markdown(issue, entries):
    name = lambda value, default: (value or {}).get('name') or default
    labels = ', '.join(label['name'] for label in (issue.get('labels') or {}).get('nodes') or []) or 'none'
    team = issue.get('team') or {}
    facts = [
        ('State', name(issue.get('state'), 'unknown')),
        ('Assignee', name(issue.get('assignee'), 'Unassigned')),
        ('Priority', issue.get('priorityLabel') or 'No priority'),
        ('Team', team.get('key') or team.get('name') or 'unknown'),
        ('Project', name(issue.get('project'), 'none')),
        ('Labels', labels),
        ('Created', f"{stamp(issue.get('createdAt'))} by {name(issue.get('creator'), 'unknown')}".strip()),
        ('Link', issue.get('url') or ''),
    ]
    text = f"# {issue['identifier']}: {issue['title']}\n\n"
    text += ''.join(f'- **{label}:** {value}\n' for label, value in facts)
    text += f"\n---\n\n{(issue.get('description') or '').strip() or '_No description._'}\n\n---\n\n## Comments ({len(entries)})\n"
    for entry in entries:
        reply = ' (reply)' if entry.get('parent') else ''
        text += f"\n### {name(entry.get('user'), 'Unknown')} | {stamp(entry.get('createdAt'))}{reply}\n\n{(entry.get('body') or '').strip()}\n"
    if not entries:
        text += '\n_No comments._\n'
    return text


def save_details(identifier, content):
    if not re.fullmatch(r'[A-Za-z0-9_-]+', identifier):
        raise ValueError(f'Unexpected issue identifier {identifier!r}')
    directory = Path(os.environ.get('XDG_STATE_HOME') or Path.home() / '.local/state') / 'taskwarrior-tui/linear-details'
    directory.mkdir(parents=True, exist_ok=True)
    path = directory / f'{identifier}.md'
    path.write_text(content)
    return path


def show(path):
    """Page the file rendered by glow, else page it raw.

    glow -p pads lines that less then wraps into blank rows, and glow drops
    colour when piped, so render with a forced colour profile and page with less -R.
    GLAMOUR_STYLE picks the glow style; the default is dark.
    """
    glow = shutil.which('glow')
    if glow and sys.stdout.isatty():
        width = max(40, min(shutil.get_terminal_size((100, 30)).columns - 2, 120))
        style = os.environ.get('GLAMOUR_STYLE') or 'dark'
        rendered = subprocess.run([glow, '-s', style, '-w', str(width), str(path)], capture_output=True, text=True,
                                  env=dict(os.environ, CLICOLOR_FORCE='1'), timeout=30)
        if rendered.returncode == 0 and rendered.stdout.strip():
            subprocess.run(['less', '-R'], input=rendered.stdout, text=True, check=True)
            return
    pager = shlex.split(os.environ.get('PAGER') or 'less -R')
    subprocess.run(pager + [str(path)], check=True)


def team_state(team_id, name, kind):
    """The team's one workflow state with this name (case and spaces ignored) and type."""
    cursor, seen, states = None, set(), []
    wanted = name.lower().replace(' ', '')
    while True:
        team = graphql('''query($id:String!,$cursor:String) { team(id:$id) { states(first:50,after:$cursor) { nodes { id name type } pageInfo { hasNextPage endCursor } } } }''', {'id': team_id, 'cursor': cursor})['team']
        if not team:
            raise RuntimeError('Team not found')
        page = team['states']
        states.extend(s for s in page['nodes'] if s['name'].lower().replace(' ', '') == wanted and s['type'] == kind)
        if not page['pageInfo']['hasNextPage']:
            break
        cursor = page['pageInfo']['endCursor']
        if not cursor or cursor in seen:
            raise RuntimeError('Linear state pagination incomplete')
        seen.add(cursor)
    if len(states) != 1:
        raise RuntimeError(f'Could not find a unique {name} state for this team')
    return states[0]


def todo_state(team_id):
    return team_state(team_id, 'Todo', 'unstarted')


def mismatch(issue, state, extra):
    """How the issue differs from the requested state and assignee, or '' when it matches."""
    problems = []
    current = issue.get('state') or {}
    if current.get('id') != state['id']:
        problems.append(f"state is {current.get('name') or 'unknown'}, not {state.get('name') or state['id']}")
    assignee = issue.get('assignee') or {}
    if 'assigneeId' in extra and assignee.get('id') != extra['assigneeId']:
        problems.append(f"assignee is {assignee['name']}" if assignee.get('name') else 'issue is unassigned')
    return '; '.join(problems)


def update(issue, state, extra=None):
    """Set the state (and any extra fields) and return the issue once Linear reads the change back.

    A read straight after a confirmed write can still return the old state, so
    the readback retries for a few seconds before it reports a mismatch.
    """
    extra = extra or {}
    result = graphql('''mutation($id:String!,$input:IssueUpdateInput!) { issueUpdate(id:$id,input:$input) { success } }''', {'id': issue['id'], 'input': {'stateId': state['id'], **extra}})
    if not result['issueUpdate']['success']:
        raise RuntimeError('Linear did not confirm the update')
    for attempt, delay in enumerate(READBACK_DELAYS + (None,)):
        actual = issue_details(issue['id'])
        problem = mismatch(actual, state, extra)
        if not problem:
            return actual
        if delay is None:
            name = issue.get('identifier') or issue['id']
            raise RuntimeError(f'Linear readback did not match the requested change to {name}: {problem}')
        if attempt == 0:
            print('Waiting for Linear to show the change...', flush=True)
        time.sleep(delay)


def accept(identifier):
    """Move the issue to its team's Backlog, keeping the assignee."""
    issue = issue_details(identifier)
    return update(issue, team_state(issue['team']['id'], 'Backlog', 'backlog'))


def decline(identifier, reason):
    """Move the issue to Canceled, then post the reason. Returns (issue, warnings)."""
    issue = issue_details(identifier)
    actual = update(issue, team_state(issue['team']['id'], 'Canceled', 'canceled'))
    warnings = []
    if reason:
        try:
            created = graphql('''mutation($input:CommentCreateInput!) { commentCreate(input:$input) { success } }''', {'input': {'issueId': actual['id'], 'body': reason}})
            if not created['commentCreate']['success']:
                raise RuntimeError('Linear did not confirm the comment')
        except (OSError, RuntimeError, KeyError) as error:
            warnings.append('The decline reason was not posted: ' + str(error))
    return actual, warnings


def assign(identifier, user, draft):
    """Assign and move to Todo, verified by readback. Returns (issue, draft note, warnings)."""
    issue = issue_details(identifier)
    actual = update(issue, todo_state(issue['team']['id']), {'assigneeId': user['id']})
    note, warnings = '', []
    if draft and user['id'] == SELF_ID:
        note = 'no draft to yourself'
    elif draft:
        try:
            queue_draft(actual, user)
            note = 'draft queued'
        except (OSError, ValueError, KeyError) as error:
            warnings.append('Slack draft could not be queued: ' + str(error))
    return actual, note, warnings


def picker(screen, entries, label=''):
    selected, draft = 0, False
    curses.curs_set(0)
    while True:
        screen.erase()
        rows = [f'Assign {label}' if label else 'Assign Linear issue',
                f'1-{len(entries)} or Enter: assign   j/k: move   Space: Slack draft   Esc: cancel', '']
        rows += [f"{'>' if i == selected else ' '} {i + 1}  {entry['name']}" for i, entry in enumerate(entries)]
        rows += ['', f"[{'x' if draft else ' '}] Draft a Slack message to the assignee"]
        height, width = screen.getmaxyx()
        for y, line in enumerate(rows[:max(0, height - 1)]):
            screen.addnstr(y, 0, line, max(0, width - 1))
        screen.refresh()
        key = screen.getch()
        if key in (27, ord('q')):
            return None
        if ord('1') <= key < ord('1') + len(entries):
            return entries[key - ord('1')], draft
        if key in (curses.KEY_UP, ord('k')):
            selected = (selected - 1) % len(entries)
        elif key in (curses.KEY_DOWN, ord('j')):
            selected = (selected + 1) % len(entries)
        elif key == ord(' '):
            draft = not draft
        elif key in (10, 13, curses.KEY_ENTER):
            return entries[selected], draft


def reason_prompt(screen, label):
    """Read an optional decline reason. Enter declines, Esc cancels (None)."""
    text = ''
    curses.curs_set(1)
    while True:
        screen.erase()
        rows = [f'Decline {label}', 'Enter: decline   Esc: cancel', '', 'Reason (optional, posted as a comment):', '> ' + text]
        height, width = screen.getmaxyx()
        for y, line in enumerate(rows[:max(0, height - 1)]):
            screen.addnstr(y, 0, line, max(0, width - 1))
        screen.refresh()
        key = screen.get_wch()
        if key in ('\x1b', 27):
            return None
        if key in ('\n', '\r', 10, 13, curses.KEY_ENTER):
            return text.strip()
        if key in (curses.KEY_BACKSPACE, '\x7f', '\b', 127, 8):
            text = text[:-1]
        elif isinstance(key, str) and key.isprintable():
            text += key


def finish(path, line, warnings):
    """Write the outcome line for the TUI; show warnings and wait so they are read."""
    Path(path).write_text(line + '\n')
    if warnings:
        print(line)
        for warning in warnings:
            print(warning)
        input('Press Enter to return to the TUI. ')


def main(argv):
    actions = ('assign', 'accept', 'decline', 'details')
    if len(argv) < 2 or argv[0] not in actions or (argv[0] != 'details' and len(argv) < 3):
        raise ValueError('usage: linear_triage.py assign|accept|decline <issue> <result-file> [<title>] | details <issue>')
    action, identifier = argv[0], argv[1]
    if action == 'details':
        issue = issue_details(identifier)
        show(save_details(issue['identifier'], details_markdown(issue, comments(issue['id']))))
        return
    label = f"{identifier}: {argv[3]}" if len(argv) > 3 and argv[3] else identifier
    if action == 'accept':
        print(f'Accepting {identifier} into Backlog...', flush=True)
        issue = accept(identifier)
        finish(argv[2], f"{issue['identifier']} → {issue['state']['name']}", [])
        return
    # Esc otherwise waits a full second for an escape sequence.
    os.environ.setdefault('ESCDELAY', '25')
    if action == 'decline':
        reason = curses.wrapper(reason_prompt, label)
        if reason is None:
            return
        print(f'Declining {identifier}...', flush=True)
        issue, warnings = decline(identifier, reason)
        finish(argv[2], f"{issue['identifier']} → {issue['state']['name']}", warnings)
        return
    choice = curses.wrapper(picker, users(), label)
    if not choice:
        return
    print(f'Assigning {identifier} to {choice[0]["name"]}...', flush=True)
    issue, note, warnings = assign(identifier, *choice)
    # One line the TUI shows while it syncs the task, for example "ENG-1 → Dmytro, draft queued".
    finish(argv[2], f"{issue['identifier']} → {choice[0]['name']}{', ' + note if note else ''}", warnings)


if __name__ == '__main__':
    try:
        main(sys.argv[1:])
    except Exception as error:
        print(f'Linear Triage: {error}', file=sys.stderr)
        if sys.stdin.isatty():
            input('Press Enter to return to the TUI. ')
        sys.exit(1)
