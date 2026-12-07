#!/usr/bin/env node
import { spawnSync } from 'node:child_process'
import { existsSync, readdirSync, readFileSync, realpathSync, statSync } from 'node:fs'
import { createRequire } from 'node:module'
import { dirname, isAbsolute, join, relative, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const PINNED_BACKLOG_VERSION = '1.57.4'
const THIS_REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const TOOLING_MANIFEST = join('tools', 'backlog', 'package.json')
const requireTool = createRequire(join(THIS_REPO_ROOT, TOOLING_MANIFEST))
const YAML = requireTool('yaml')
const BACKLOG_CLI_JS = join(THIS_REPO_ROOT, dirname(TOOLING_MANIFEST), 'node_modules', 'backlog.md', 'cli.js')
const TASK_FILENAME_RE = /^dgoal-\d+(?:\.\d+)*(?:\s*-.*)?\.md$/i

const REQUIRED_CONFIG_TYPES = {
  project_name: 'string',
  default_status: 'string',
  statuses: 'array',
  date_format: 'string',
  auto_open_browser: 'boolean',
  default_port: 'number',
  browser_hostname: 'string',
  remote_operations: 'boolean',
  auto_commit: 'boolean',
  check_active_branches: 'boolean',
  active_branch_days: 'number',
  task_prefix: 'string',
}

function parseFrontmatter(content, filePath) {
  const match = content.match(/^---\r?\n([\s\S]*?)\r?\n---(?:\r?\n|$)/)
  if (!match) {
    throw new Error(`${filePath}: missing YAML frontmatter`)
  }
  const parsed = YAML.parse(match[1])
  if (!parsed || typeof parsed !== 'object') {
    throw new Error(`${filePath}: invalid YAML frontmatter`)
  }
  return parsed
}

function collectMarkdownFiles(dir, { taskOnly = false } = {}) {
  if (!existsSync(dir)) return []
  return readdirSync(dir, { withFileTypes: true })
    .filter((entry) => {
      if (!entry.isFile() || !entry.name.endsWith('.md')) return false
      return taskOnly ? TASK_FILENAME_RE.test(entry.name) : true
    })
    .map((entry) => join(dir, entry.name))
    .sort()
}

function normalizeTaskId(raw) {
  const trimmed = String(raw).trim().toUpperCase()
  const match = trimmed.match(/^([A-Z]+)-([0-9]+(?:\.[0-9]+)*)$/)
  if (!match) return trimmed
  const segments = match[2]
    .split('.')
    .map((seg) => seg.replace(/^0+(?=\d)/, ''))
    .join('.')
  return `${match[1]}-${segments}`
}

function stripFencesAndComments(markdown) {
  const keptLines = []
  let openFence = null
  let inComment = false

  for (let line of markdown.split(/\r?\n/)) {
    if (inComment) {
      const endIdx = line.indexOf('-->')
      if (endIdx === -1) continue
      line = line.slice(endIdx + 3)
      inComment = false
    }

    if (openFence !== null) {
      const closeMatch = line.match(/^ {0,3}(`{3,}|~{3,})\s*$/)
      if (closeMatch && closeMatch[1][0] === openFence.char && closeMatch[1].length >= openFence.len) {
        openFence = null
      }
      continue
    }

    // Check for a fence opener before scanning for comments so `<!--` in an info string does not open a comment.
    const openMatch = line.match(/^ {0,3}(`{3,}|~{3,})(.*)$/)
    if (openMatch) {
      const marker = openMatch[1]
      const info = openMatch[2] ?? ''
      if (marker[0] === '~' || !info.includes('`')) {
        openFence = { char: marker[0], len: marker.length }
        continue
      }
    }

    let visibleLine = ''
    let pos = 0
    while (pos < line.length) {
      const startIdx = line.indexOf('<!--', pos)
      if (startIdx === -1) {
        visibleLine += line.slice(pos)
        break
      }
      visibleLine += line.slice(pos, startIdx)
      const endIdx = line.indexOf('-->', startIdx + 4)
      if (endIdx === -1) {
        inComment = true
        break
      }
      pos = endIdx + 3
    }

    keptLines.push(visibleLine)
  }

  return keptLines.join('\n')
}

function hasDesignatedArchiveNavigationLink(docsBacklogContent, root) {
  if (!existsSync(join(root, 'backlog', 'tasks'))) return false
  const visible = stripFencesAndComments(docsBacklogContent)
  const visibleIntro = visible.split(/^##\s/m, 1)[0]
  return /^>\s*\*\*Live curated goals:\*\*\s+Active goal rankings now live in \[(?:`[^`\n]+`|[^\]`\n]+)\]\(\.\.\/backlog\/tasks\/\)/m.test(
    visibleIntro,
  )
}

function isWithinRoot(rootReal, targetPath) {
  const rel = relative(rootReal, targetPath)
  return Boolean(rel) && !rel.startsWith('..') && !isAbsolute(rel)
}

function isRepoLocalTargetValid(rootReal, root, target) {
  const filePart = target.split('#')[0].split('?')[0]
  if (!filePart || isAbsolute(filePart)) return false
  const requiresTrailingDir = /(?:[\\/]\.?)$/.test(filePart)
  const segments = filePart.split(/[\\/]/).filter((s) => s && s !== '.')
  if (segments.length === 0) return false
  let depth = 0
  let cur = root
  for (let i = 0; i < segments.length; i += 1) {
    const seg = segments[i]
    const mustBeDir = i < segments.length - 1 || requiresTrailingDir
    if (seg === '..') {
      depth -= 1
      if (depth < 0) return false
      if (!existsSync(cur) || !statSync(cur).isDirectory()) return false
      const parentReal = dirname(realpathSync(cur))
      if (parentReal !== rootReal && !isWithinRoot(rootReal, parentReal)) return false
      cur = parentReal
    } else {
      depth += 1
      cur = join(cur, seg)
      if (!existsSync(cur)) return false
      if (mustBeDir && !statSync(cur).isDirectory()) return false
      const curReal = realpathSync(cur)
      if (!isWithinRoot(rootReal, curReal)) return false
    }
  }
  if (depth <= 0 || !existsSync(cur)) return false
  if (requiresTrailingDir && !statSync(cur).isDirectory()) return false
  return isWithinRoot(rootReal, realpathSync(cur))
}

function parseSupportedBlockConfig(configRaw) {
  const normalizedRaw = configRaw.replace(/^\uFEFF/, '')
  const doc = YAML.parseDocument(normalizedRaw)
  if (doc.errors.length > 0) return null
  if (!YAML.isMap(doc.contents) || doc.contents.flow) return null
  let expectedIndent = null
  for (const pair of doc.contents.items) {
    if (!YAML.isScalar(pair.key) || pair.key.type !== 'PLAIN' || !pair.key.range) return null
    const keyName = String(pair.key.value)
    if (!/^[a-z_][a-z0-9_]*$/.test(keyName)) return null
    const [keyStart, keyEnd] = pair.key.range
    const lineStart = normalizedRaw.lastIndexOf('\n', keyStart - 1) + 1
    const beforeKey = normalizedRaw.slice(lineStart, keyStart)
    if (!/^[ \t]*$/.test(beforeKey)) return null
    if (expectedIndent === null) expectedIndent = beforeKey
    else if (beforeKey !== expectedIndent) return null
    if (!/^[ \t]*:/.test(normalizedRaw.slice(keyEnd))) return null
  }
  const value = doc.toJS()
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null
  return value
}

function defaultExecDoctor(root) {
  return spawnSync(process.execPath, [BACKLOG_CLI_JS, 'doctor'], {
    cwd: root,
    env: { ...process.env, BACKLOG_CWD: root },
    encoding: 'utf8',
  })
}

export function validateBacklogRepo(repoRoot = process.cwd(), { execDoctor = defaultExecDoctor } = {}) {
  const errors = []
  const root = resolve(repoRoot)
  const rootReal = existsSync(root) ? realpathSync(root) : root
  let offlinePreconditionsMet = true

  const pkgPath = join(root, TOOLING_MANIFEST)
  if (!existsSync(pkgPath)) {
    errors.push('tools/backlog/package.json is missing')
    offlinePreconditionsMet = false
  } else {
    const pkg = JSON.parse(readFileSync(pkgPath, 'utf8'))
    const version = pkg.devDependencies?.['backlog.md'] ?? pkg.dependencies?.['backlog.md']
    if (version !== PINNED_BACKLOG_VERSION) {
      errors.push(
        `tools/backlog/package.json must pin backlog.md to exact ${PINNED_BACKLOG_VERSION} (got ${String(version)})`,
      )
      offlinePreconditionsMet = false
    }
  }

  const shadowRootConfig = join(root, 'backlog.config.yml')
  if (existsSync(shadowRootConfig)) {
    errors.push('root backlog.config.yml shadows backlog/config.yml and is not allowed')
    offlinePreconditionsMet = false
  }

  const configPath = join(root, 'backlog', 'config.yml')
  if (!existsSync(configPath)) {
    errors.push('backlog/config.yml is missing')
    offlinePreconditionsMet = false
  } else {
    const configRaw = readFileSync(configPath, 'utf8')
    const config = parseSupportedBlockConfig(configRaw)
    if (!config) {
      errors.push('backlog/config.yml must use unquoted top-level line-form YAML keys supported by Backlog.md')
      offlinePreconditionsMet = false
    } else {
      if (config.milestones !== undefined) {
        errors.push('backlog/config.yml contains legacy milestones key (would trigger CLI config migration)')
        offlinePreconditionsMet = false
      }
      for (const [key, expectedType] of Object.entries(REQUIRED_CONFIG_TYPES)) {
        const val = config[key]
        if (val === undefined) {
          errors.push(`backlog/config.yml is missing required key ${key} (would trigger CLI config migration)`)
          offlinePreconditionsMet = false
        } else if (expectedType === 'array' ? !Array.isArray(val) : typeof val !== expectedType) {
          errors.push(
            `backlog/config.yml key ${key} must be ${expectedType} (got ${typeof val}, would trigger CLI config migration)`,
          )
          offlinePreconditionsMet = false
        }
      }
      if (config.task_prefix !== 'DGOAL') {
        errors.push(`backlog/config.yml task_prefix must be "DGOAL" (got ${String(config.task_prefix)})`)
        offlinePreconditionsMet = false
      }
      if (config.remote_operations !== false) {
        errors.push('backlog/config.yml remote_operations must be false')
        offlinePreconditionsMet = false
      }
      if (config.auto_commit !== false) {
        errors.push('backlog/config.yml auto_commit must be false')
        offlinePreconditionsMet = false
      }
    }
  }

  const docsBacklogPath = join(root, 'docs', 'BACKLOG.md')
  if (!existsSync(docsBacklogPath)) {
    errors.push('docs/BACKLOG.md is missing')
  } else {
    const docsBacklog = readFileSync(docsBacklogPath, 'utf8')
    if (!hasDesignatedArchiveNavigationLink(docsBacklog, root)) {
      errors.push('docs/BACKLOG.md must contain the designated Live curated goals link to ../backlog/tasks/')
    }
  }

  if (!offlinePreconditionsMet) {
    return { ok: false, errors, count: 0 }
  }

  if (!existsSync(BACKLOG_CLI_JS)) {
    errors.push(`pinned backlog CLI entrypoint not found at ${BACKLOG_CLI_JS}`)
  } else {
    const doctor = execDoctor(root)
    const output = `${doctor.stdout ?? ''}\n${doctor.stderr ?? ''}`.trim()
    if (
      doctor.status !== 0 ||
      !output.includes('No duplicate IDs, self-referential dependencies, or dependency cycles found.')
    ) {
      errors.push(`backlog doctor failed: ${output || `exit ${String(doctor.status)}`}`)
    }
  }

  const activeTaskFiles = collectMarkdownFiles(join(root, 'backlog', 'tasks'), { taskOnly: true })
  const archivedTaskFiles = [
    ...collectMarkdownFiles(join(root, 'backlog', 'archive', 'tasks'), { taskOnly: true }),
    ...collectMarkdownFiles(join(root, 'backlog', 'completed'), { taskOnly: true }),
  ]
  const activeDraftFiles = collectMarkdownFiles(join(root, 'backlog', 'drafts'))

  const knownTaskIds = new Set()
  const activeItems = []

  for (const filePath of [...activeTaskFiles, ...archivedTaskFiles]) {
    const rel = filePath.slice(root.length + 1).replace(/\\/g, '/')
    try {
      const fm = parseFrontmatter(readFileSync(filePath, 'utf8'), rel)
      if (typeof fm.id !== 'string' || fm.id.trim() === '') {
        errors.push(`${rel}: missing frontmatter id`)
        continue
      }
      knownTaskIds.add(normalizeTaskId(fm.id))
      if (activeTaskFiles.includes(filePath)) {
        activeItems.push({ rel, fm })
      }
    } catch (err) {
      errors.push(err.message)
    }
  }

  for (const filePath of activeDraftFiles) {
    const rel = filePath.slice(root.length + 1).replace(/\\/g, '/')
    try {
      const fm = parseFrontmatter(readFileSync(filePath, 'utf8'), rel)
      if (typeof fm.id !== 'string' || fm.id.trim() === '') {
        errors.push(`${rel}: missing frontmatter id`)
        continue
      }
      activeItems.push({ rel, fm })
    } catch (err) {
      errors.push(err.message)
    }
  }

  for (const { rel, fm } of activeItems) {
    const deps = Array.isArray(fm.dependencies) ? fm.dependencies : []
    for (const dep of deps) {
      if (typeof dep !== 'string' || !knownTaskIds.has(normalizeTaskId(dep))) {
        errors.push(`${rel}: missing dependency target ${String(dep)}`)
      }
    }
    if (fm.parent_task_id !== undefined && fm.parent_task_id !== null && fm.parent_task_id !== '') {
      if (typeof fm.parent_task_id !== 'string' || !knownTaskIds.has(normalizeTaskId(fm.parent_task_id))) {
        errors.push(`${rel}: missing parent_task_id target ${String(fm.parent_task_id)}`)
      }
    }
    for (const field of ['documentation', 'references']) {
      const links = Array.isArray(fm[field]) ? fm[field] : []
      for (const target of links) {
        if (typeof target !== 'string' || /^https?:\/\//i.test(target)) continue
        if (!isRepoLocalTargetValid(rootReal, root, target)) {
          errors.push(`${rel}: missing or out-of-checkout ${field} target ${target}`)
        }
      }
    }
  }

  return { ok: errors.length === 0, errors, count: activeItems.length }
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const result = validateBacklogRepo(process.cwd())
  if (!result.ok) {
    console.error(`[validate-backlog] FAIL (${result.errors.length} error(s)):`)
    for (const error of result.errors) console.error(`- ${error}`)
    process.exit(1)
  }
  console.log(`[validate-backlog] PASS (${result.count} curated active/draft backlog items verified)`)
}
