/** How Codex gets past its trust step for a project's hooks. Skipping it is
 *  allowed only inside a container, whose Codex and home are thrown away.
 *  Returns the arguments that skip it, or `skip`: why Codex cannot run. */
export function codexTrust({ contained, askTrust }) {
  if (askTrust) return { args: [] }
  if (contained) return { args: ['--dangerously-bypass-hook-trust'] }
  return {
    args: [],
    skip: 'not in a container, so a person must trust its hooks: --ask-codex-trust'
  }
}
