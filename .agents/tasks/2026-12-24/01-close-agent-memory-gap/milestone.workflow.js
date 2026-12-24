export const meta = {
  name: 'gap-milestone',
  description: 'Implement one gap-closure milestone on main, review it with Opus, fix blocking findings',
  phases: [{title: 'Implement'}, {title: 'Review', model: 'opus'}, {title: 'Fix'}],
}
const {milestone, baseSha, localCargo, ciFailure, notes} = args
const dir = '.agents/tasks/2026-12-24/01-close-agent-memory-gap'
const rules = `Repository /data/PROJECTS/ashutoshpw/open-obsidian, branch main. Read ${dir}/plan.md and the ${milestone} section of ${dir}/references/milestones.md.
Rules: two clippy lints already in crates/doc/src/markdown_preview.rs fail on local Rust 1.95 but pass CI; leave them. Keep build output out of git (target/ is not ignored).
Rules: work on main; no new branch or worktree; do NOT push; never --no-verify or force. Small focused commits with feat:/fix:/test:/docs: subjects.
No new third-party dependency. unsafe_code is forbidden; MSRV 1.95. Respect the crate layer map in xtask/src/main.rs.
Every agent/CLI write needs in-app preview. No listening network socket. Do not edit .agents/tasks/2026-10-07/. If you change src, tests, fixtures, config, scripts or workflows, update its inventory.json or report that you could not.
${localCargo ? 'Run cargo fmt, cargo clippy --all-targets -- -D warnings, cargo test and cargo xtask layers before each commit. These are not acceptance evidence.' : 'Do NOT run cargo, tests, builds or the app locally; CI is the only validation. Read signatures carefully.'}`

const REVIEW = {type: 'object', required: ['findings'], properties: {findings: {type: 'array', items: {
  type: 'object', required: ['severity', 'summary', 'evidence'],
  properties: {severity: {enum: ['blocking', 'minor']}, summary: {type: 'string'}, evidence: {type: 'string'}}}}}}

phase('Implement')
const built = await agent(`${rules}\n${ciFailure ? 'CI failed on the pushed milestone. Fix exactly this:\n' + ciFailure : 'Implement milestone ' + milestone + ' with tests.'}${notes ? '\nAlso handle: ' + notes : ''}\nReturn the commit SHAs, what is left undone, and what you could not verify.`,
  {model: 'sonnet', label: `implement:${milestone}`, phase: 'Implement'})
if (!built) return {passed: false, reason: 'implementer died'}

let findings = []
for (let round = 0; round < 3; round++) {
  const review = await agent(`Review only, do not edit. ${rules}\nJudge the real diff 'git diff ${baseSha}..HEAD' against every acceptance line for ${milestone} and the rules. Check that Rust signatures and imports used actually exist. Blocking = criterion unmet, broken, or a rule violated.`,
    {model: 'opus', label: `review:${milestone}:${round + 1}`, phase: 'Review', schema: REVIEW})
  if (!review) return {passed: false, reason: 'reviewer died', built}
  findings = review.findings
  const blocking = findings.filter(f => f.severity === 'blocking')
  if (!blocking.length) return {passed: true, built, minor: findings}
  if (round === 2) break
  await agent(`${rules}\nFix these blocking review findings and commit:\n${JSON.stringify(blocking)}`,
    {model: 'sonnet', label: `fix:${milestone}:${round + 1}`, phase: 'Fix'})
}
return {passed: false, reason: 'blocking findings after 2 fix rounds', findings, built}
