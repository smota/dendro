import test from 'node:test'
import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, mkdirSync, readdirSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, join, resolve } from 'node:path'
import { validateBacklogRepo } from '../validate-backlog.mjs'

function makeFixtureRepo(
  t,
  {
    pkgVersion = '1.57.4',
    yamlVersion = '2.9.1',
    remoteOps = false,
    autoCommit = false,
    taskPrefix = 'DGOAL',
    omitKeys = [],
    overrides = {},
    extraLines = [],
    rawConfig = null,
  } = {},
) {
  const dir = mkdtempSync(join(tmpdir(), 'dendro-backlog-test-'))
  t.after(() => rmSync(dir, { recursive: true, force: true }))
  mkdirSync(join(dir, 'backlog', 'tasks'), { recursive: true })
  mkdirSync(join(dir, 'backlog', 'drafts'), { recursive: true })
  mkdirSync(join(dir, 'backlog', 'archive', 'tasks'), { recursive: true })
  mkdirSync(join(dir, 'backlog', 'completed'), { recursive: true })
  mkdirSync(join(dir, 'backlog', 'milestones'), { recursive: true })
  mkdirSync(join(dir, 'docs'), { recursive: true })
  mkdirSync(join(dir, 'tools', 'backlog'), { recursive: true })
  writeFileSync(
    join(dir, 'tools', 'backlog', 'package.json'),
    JSON.stringify({ name: 'fixture', devDependencies: { 'backlog.md': pkgVersion, yaml: yamlVersion } }),
  )
  if (rawConfig !== null) {
    writeFileSync(join(dir, 'backlog', 'config.yml'), rawConfig)
  } else {
    const defaults = {
      project_name: '"Dendro"',
      default_status: '"To Do"',
      statuses: '["To Do", "In Progress", "Done"]',
      labels: '[]',
      date_format: '"yyyy-mm-dd"',
      max_column_width: '20',
      auto_open_browser: 'true',
      default_port: '6420',
      browser_hostname: '"127.0.0.1"',
      remote_operations: String(remoteOps),
      auto_commit: String(autoCommit),
      filesystem_only: 'false',
      bypass_git_hooks: 'false',
      check_active_branches: 'true',
      active_branch_days: '30',
      task_prefix: `"${taskPrefix}"`,
      ...overrides,
    }
    const configLines = Object.entries(defaults)
      .filter(([k]) => !omitKeys.includes(k))
      .map(([k, v]) => `${k}: ${v}`)
      .concat(extraLines)
      .join('\n')
    writeFileSync(join(dir, 'backlog', 'config.yml'), `${configLines}\n`)
  }
  writeFileSync(
    join(dir, 'docs', 'BACKLOG.md'),
    '# Historical\n\n> **Live curated goals:** Active goal rankings now live in [../backlog/tasks/](../backlog/tasks/).\n',
  )
  return dir
}

test('repository backlog configuration and curated goals pass validation', () => {
  const result = validateBacklogRepo(resolve(process.cwd()))
  assert.equal(result.ok, true, result.errors.join('; '))
})

test('rejects mismatched installed tooling before launching doctor', (t) => {
  for (const [mismatchedPackage, expectedVersion] of [
    ['backlog.md', '1.57.4'],
    ['yaml', '2.9.1'],
    ['backlog.md-test-platform', '1.57.4'],
  ]) {
    const dir = makeFixtureRepo(t)
    const modulesDir = join(dir, 'tools', 'backlog', 'node_modules')
    for (const [name, version] of [
      ['backlog.md', '1.57.4'],
      ['yaml', '2.9.1'],
      ['backlog.md-test-platform', '1.57.4'],
    ]) {
      const packageDir = join(modulesDir, name)
      mkdirSync(packageDir, { recursive: true })
      writeFileSync(join(packageDir, 'package.json'), JSON.stringify({
        version: name === mismatchedPackage ? '0.0.0' : version,
      }))
    }
    const binary = join(modulesDir, 'backlog.md-test-platform', 'not-an-executable')
    writeFileSync(
      join(modulesDir, 'backlog.md', 'resolveBinary.cjs'),
      `exports.resolveBinaryPath = () => ${JSON.stringify(binary)};\n`,
    )
    const result = validateBacklogRepo(dir, {
      toolingRoot: dir,
      execDoctor: () => assert.fail('doctor launched with a mismatched package'),
    })

    assert.equal(result.ok, false)
    assert.ok(
      result.errors.includes(`installed ${mismatchedPackage} must be ${expectedVersion} (found 0.0.0)`),
      result.errors.join('; '),
    )
  }
})

test('matches Backlog.md for display values near nested and multiline settings', (t) => {
  const dir = makeFixtureRepo(t, {
    extraLines: [
      'metadata:\n  max_column_width: 30',
      'notes: |\n  max_column_width: 40',
    ],
  })
  const result = validateBacklogRepo(dir)
  assert.equal(result.ok, true, result.errors.join('; '))
  const cli = resolve('tools', 'backlog', 'node_modules', 'backlog.md', 'cli.js')
  const displayWidth = execFileSync(process.execPath, [cli, 'config', 'get', 'maxColumnWidth'], {
    cwd: dir,
    env: { ...process.env, BACKLOG_CWD: dir },
    stdio: ['ignore', 'pipe', 'pipe'],
    timeout: 10_000,
    encoding: 'utf8',
  })
  assert.equal(displayWidth.trim(), '20')
})

test('rejects canonical and archived duplicate backlog IDs with ID and path diagnostics', (t) => {
  const dir = makeFixtureRepo(t)
  writeFileSync(
    join(dir, 'backlog', 'tasks', 'dgoal-1 - First.md'),
    '---\nid: DGOAL-1\ntitle: First\ndependencies: []\ndocumentation:\n  - docs/BACKLOG.md\n---\n',
  )
  const baseline = validateBacklogRepo(dir)
  assert.equal(baseline.ok, true, baseline.errors.join('; '))

  writeFileSync(
    join(dir, 'backlog', 'archive', 'tasks', 'dgoal-1 - Archived.md'),
    '---\nid: dgoal-1\ntitle: Archived duplicate\n---\n',
  )
  const result = validateBacklogRepo(dir)
  assert.equal(result.ok, false)
  const diag = result.errors.find((e) => e.includes('backlog doctor failed:'))
  assert.ok(diag, `expected backlog doctor diagnostic, got: ${result.errors.join('; ')}`)
  assert.match(diag, /DGOAL-1/i)
  assert.ok(diag.includes('dgoal-1 - First.md'), diag)
  assert.ok(diag.includes('dgoal-1 - Archived.md'), diag)
})

test('matches configured dgoal task corpus, accepts section links, and rejects missing, wrong-prefix, file-traversal, trailing-slash, or alias-escape targets', (t) => {
  const dir = makeFixtureRepo(t)
  const outsideDir = mkdtempSync(join(tmpdir(), 'dendro-outside-dir-'))
  t.after(() => rmSync(outsideDir, { recursive: true, force: true }))
  writeFileSync(join(outsideDir, 'secret.md'), '# Outside target\n')

  const aliasType = process.platform === 'win32' ? 'junction' : 'dir'
  symlinkSync(outsideDir, join(dir, 'docs', 'alias-outside'), aliasType)

  writeFileSync(
    join(dir, 'backlog', 'completed', 'dgoal-1 - Completed.md'),
    '---\nid: DGOAL-1\ntitle: Completed legacy task\n---\n',
  )
  writeFileSync(
    join(dir, 'backlog', 'tasks', 'dgoal-1.2 - Subtask.md'),
    '---\nid: DGOAL-1.2\ntitle: Subtask\nparent_task_id: DGOAL-01\n---\n',
  )
  writeFileSync(
    join(dir, 'backlog', 'tasks', 'dgoal-2 - Active.md'),
    '---\nid: DGOAL-2\ntitle: Active\ndependencies:\n  - DGOAL-01.02\nparent_task_id: DGOAL-01.02\ndocumentation:\n  - docs/BACKLOG.md#goal-10\nreferences:\n  - docs/BACKLOG.md#goal-9\n  - https://github.com/smota/dendro/issues/142\n---\n',
  )
  assert.equal(validateBacklogRepo(dir).ok, true)

  const leaveAndReenter = `docs/../../${basename(dir)}/docs/BACKLOG.md`
  const missingDirParent = 'docs/missing-dir/../BACKLOG.md'
  const fileAsDirParent = 'docs/BACKLOG.md/../BACKLOG.md'
  const fileTrailingSlash = 'docs/BACKLOG.md/'
  const fileTrailingDot = 'docs/BACKLOG.md/.'
  const aliasParentEscape = `docs/alias-outside/../${basename(outsideDir)}/secret.md`
  writeFileSync(
    join(dir, 'backlog', 'tasks', 'task-99 - WrongPrefix.md'),
    '---\nid: DGOAL-99\ntitle: Wrong prefix file\n---\n',
  )
  writeFileSync(
    join(dir, 'backlog', 'tasks', 'dgoal-2 - Active.md'),
    `---\nid: DGOAL-2\ntitle: Active\ndependencies:\n  - DGOAL-99\nparent_task_id: DGOAL-99\ndocumentation:\n  - docs/alias-outside/secret.md\n  - ${missingDirParent}\n  - ${fileAsDirParent}\n  - ${fileTrailingSlash}\n  - ${fileTrailingDot}\n  - ${leaveAndReenter}\nreferences:\n  - ${aliasParentEscape}\n  - docs/MISSING_REF.md\n---\n`,
  )
  const bad = validateBacklogRepo(dir)
  assert.equal(bad.ok, false)
  assert.ok(bad.errors.some((e) => e.includes('missing dependency target DGOAL-99')))
  assert.ok(bad.errors.some((e) => e.includes('missing parent_task_id target DGOAL-99')))
  assert.ok(bad.errors.some((e) => e.includes('missing or out-of-checkout documentation target docs/alias-outside/secret.md')))
  assert.ok(bad.errors.some((e) => e.includes(`missing or out-of-checkout documentation target ${missingDirParent}`)))
  assert.ok(bad.errors.some((e) => e.includes(`missing or out-of-checkout documentation target ${fileAsDirParent}`)))
  assert.ok(bad.errors.includes(`backlog/tasks/dgoal-2 - Active.md: missing or out-of-checkout documentation target ${fileTrailingSlash}`))
  assert.ok(bad.errors.includes(`backlog/tasks/dgoal-2 - Active.md: missing or out-of-checkout documentation target ${fileTrailingDot}`))
  assert.ok(bad.errors.some((e) => e.includes(`missing or out-of-checkout documentation target ${leaveAndReenter}`)))
  assert.ok(bad.errors.some((e) => e.includes(`missing or out-of-checkout references target ${aliasParentEscape}`)))
  assert.ok(bad.errors.some((e) => e.includes('missing or out-of-checkout references target docs/MISSING_REF.md')))
})

test('supports BOM/indented/block-list config, rejects unsafe/migration config without doctor launch, confines BACKLOG_CWD, and validates visible intro archive link', (t) => {
  // Block-list YAML config, UTF-8 BOM, and consistently indented root mapping must pass.
  const blockListDir = makeFixtureRepo(t, {
    overrides: {
      statuses: '\n  - To Do\n  - In Progress\n  - Done',
      labels: '\n  - goal-10',
    },
  })
  assert.equal(validateBacklogRepo(blockListDir).ok, true)

  const bomDir = makeFixtureRepo(t)
  const baseRaw = readFileSync(join(bomDir, 'backlog', 'config.yml'), 'utf8')
  writeFileSync(join(bomDir, 'backlog', 'config.yml'), `\uFEFF${baseRaw}`)
  assert.equal(validateBacklogRepo(bomDir).ok, true)

  const indentedDir = makeFixtureRepo(t)
  const indentedRaw = baseRaw
    .split('\n')
    .filter(Boolean)
    .map((l) => `  ${l}`)
    .join('\n')
  writeFileSync(join(indentedDir, 'backlog', 'config.yml'), `${indentedRaw}\n`)
  assert.equal(validateBacklogRepo(indentedDir).ok, true)

  const flowConfig = JSON.stringify({
    project_name: 'Dendro',
    default_status: 'To Do',
    statuses: ['To Do', 'In Progress', 'Done'],
    labels: [],
    date_format: 'yyyy-mm-dd',
    max_column_width: 20,
    auto_open_browser: true,
    default_port: 6420,
    browser_hostname: '127.0.0.1',
    remote_operations: false,
    auto_commit: false,
    filesystem_only: false,
    bypass_git_hooks: false,
    check_active_branches: true,
    active_branch_days: 30,
    task_prefix: 'DGOAL',
  })
  const cases = [
    { name: 'unpinned version', opts: { pkgVersion: '^1.57.4' }, expectedError: 'must pin backlog.md to exact 1.57.4' },
    { name: 'unpinned YAML', opts: { yamlVersion: '^2.9.1' }, expectedError: 'must pin yaml to exact 2.9.1' },
    { name: 'invalid labels type', opts: { overrides: { labels: '"goal-10"' } }, expectedError: 'key labels must be array' },
    { name: 'invalid max column width type', opts: { overrides: { max_column_width: '"20"' } }, expectedError: 'key max_column_width must be number' },
    { name: 'missing filesystem mode', opts: { omitKeys: ['filesystem_only'] }, expectedError: 'missing required key filesystem_only' },
    { name: 'invalid hooks type', opts: { overrides: { bypass_git_hooks: '"false"' } }, expectedError: 'key bypass_git_hooks must be boolean' },
    { name: 'remote_operations true', opts: { remoteOps: true }, expectedError: 'remote_operations must be false' },
    { name: 'auto_commit true', opts: { autoCommit: true }, expectedError: 'auto_commit must be false' },
    { name: 'wrong task_prefix', opts: { taskPrefix: 'DEND' }, expectedError: 'task_prefix must be "DGOAL"' },
    { name: 'missing default_port', opts: { omitKeys: ['default_port'] }, expectedError: 'missing required key default_port' },
    { name: 'missing auto_open_browser', opts: { omitKeys: ['auto_open_browser'] }, expectedError: 'missing required key auto_open_browser' },
    { name: 'quoted default_port scalar', opts: { overrides: { default_port: '"6420"' } }, expectedError: 'default_port must be number' },
    { name: 'quoted config key', opts: { omitKeys: ['default_port'], extraLines: ['"default_port": 6420'] }, expectedError: 'unquoted top-level line-form YAML keys' },
    { name: 'explicit YAML key syntax', opts: { omitKeys: ['remote_operations'], extraLines: ['? remote_operations\n: false'] }, expectedError: 'unquoted top-level line-form YAML keys' },
    { name: 'flow-style YAML mapping', opts: { rawConfig: `${flowConfig}\n` }, expectedError: 'unquoted top-level line-form YAML keys' },
    { name: 'legacy milestones key', opts: { extraLines: ['milestones: ["v1.0"]'] }, expectedError: 'legacy milestones key' },
  ]

  for (const tc of cases) {
    const dir = makeFixtureRepo(t, tc.opts)
    const beforeBytes = readFileSync(join(dir, 'backlog', 'config.yml'))
    const beforeMilestones = readdirSync(join(dir, 'backlog', 'milestones'))
    let doctorCalls = 0
    const res = validateBacklogRepo(dir, {
      execDoctor: () => {
        doctorCalls += 1
        return { status: 0, stdout: '', stderr: '' }
      },
    })
    assert.equal(res.ok, false, tc.name)
    assert.ok(res.errors.some((e) => e.includes(tc.expectedError)), tc.name)
    assert.equal(doctorCalls, 0, `${tc.name} must record zero doctor launches`)
    assert.deepEqual(readFileSync(join(dir, 'backlog', 'config.yml')), beforeBytes, `${tc.name} must not mutate config`)
    assert.deepEqual(readdirSync(join(dir, 'backlog', 'milestones')), beforeMilestones, `${tc.name} must not create milestones`)
  }

  // Shadow root backlog.config.yml must fail closed with zero doctor launches.
  const shadowDir = makeFixtureRepo(t)
  writeFileSync(join(shadowDir, 'backlog.config.yml'), 'remote_operations: true\n')
  let shadowDoctorCalls = 0
  const shadowRes = validateBacklogRepo(shadowDir, {
    execDoctor: () => {
      shadowDoctorCalls += 1
      return { status: 0, stdout: '', stderr: '' }
    },
  })
  assert.equal(shadowRes.ok, false)
  assert.ok(shadowRes.errors.some((e) => e.includes('shadows backlog/config.yml')))
  assert.equal(shadowDoctorCalls, 0)

  // Production launcher confinement: inherited BACKLOG_CWD pointing to another repo with duplicate IDs must not affect cleanDir.
  const cleanDir = makeFixtureRepo(t)
  const cleanConfigBefore = readFileSync(join(cleanDir, 'backlog', 'config.yml'))
  const otherDir = makeFixtureRepo(t)
  writeFileSync(join(otherDir, 'backlog', 'tasks', 'dgoal-1 - OtherA.md'), '---\nid: DGOAL-1\ntitle: OtherA\n---\n')
  writeFileSync(join(otherDir, 'backlog', 'archive', 'tasks', 'dgoal-1 - OtherB.md'), '---\nid: DGOAL-1\ntitle: OtherB\n---\n')
  const prevBacklogCwd = process.env.BACKLOG_CWD
  process.env.BACKLOG_CWD = otherDir
  t.after(() => {
    if (prevBacklogCwd === undefined) delete process.env.BACKLOG_CWD
    else process.env.BACKLOG_CWD = prevBacklogCwd
  })
  const boundRes = validateBacklogRepo(cleanDir)
  assert.equal(boundRes.ok, true, boundRes.errors.join('; '))
  assert.deepEqual(readFileSync(join(cleanDir, 'backlog', 'config.yml')), cleanConfigBefore)

  // Hidden copies (4-space indented fence inside fence, unclosed fence, shorter marker, tilde fence, HTML comment) must be rejected.
  const notice = '> **Live curated goals:** Active goal rankings now live in [../backlog/tasks/](../backlog/tasks/).'
  for (const body of [
    `# Historical\n\n\`\`\`markdown\n${notice}\n\`\`\`\n`,
    `# Historical\n\n\`\`\`markdown\n    \`\`\`\n${notice}\n\`\`\`\n`,
    `# Historical\n\n\`\`\`markdown\n${notice}\n`,
    `# Historical\n\n\`\`\`\`markdown\n\`\`\`\n${notice}\n\`\`\`\n\`\`\`\`\n`,
    `# Historical\n\n~~~\n${notice}\n~~~\n`,
    `# Historical\n\n<!--\n${notice}\n-->\n`,
    '# Historical\n\n> **Live curated goals:** ![img](../backlog/tasks/)',
    '# Historical\n\n> **Live curated goals:** `[x](../backlog/tasks/)`',
  ]) {
    const lookalikeDir = makeFixtureRepo(t)
    writeFileSync(join(lookalikeDir, 'docs', 'BACKLOG.md'), body)
    const lookalikeRes = validateBacklogRepo(lookalikeDir)
    assert.equal(lookalikeRes.ok, false, body)
    assert.ok(lookalikeRes.errors.some((e) => e.includes('must contain the designated Live curated goals link')), body)
  }

  // Visible notice after a fenced example containing ##, fence with <!-- in info string, or multiline comment containing ``` must be accepted.
  for (const body of [
    `# Historical\n\n\`\`\`markdown\n## Fake Heading\n\`\`\`\n\n${notice}\n\n## Real Section\n`,
    `# Historical\n\n\`\`\`markdown <!--\n## Fake Heading\n\`\`\`\n\n${notice}\n\n## Real Section\n`,
    `# Historical\n\n<!--\n\`\`\`\n-->\n\n${notice}\n\n## Real Section\n`,
  ]) {
    const validIntroDir = makeFixtureRepo(t)
    writeFileSync(join(validIntroDir, 'docs', 'BACKLOG.md'), body)
    assert.equal(validateBacklogRepo(validIntroDir).ok, true, body)
  }
})
