agent-browser is a web browser for visiting sites, searching, reading pages and filling forms: a real Google Chrome in the background. By default each session gets a fresh profile (no logins, cookies or history of the user's), deleted when you call `close`, after 5 minutes without a call, or when the MCP client disconnects.

- `navigate` with a `url` and no `tab` opens a background tab and returns its id as `tab`. Pass that `tab` to every other tool. `navigate` with `tab` loads a URL in that tab.
- When a task needs the user's own accounts, pass a saved profile as `profile` to the first `navigate`: it holds the logins the user made for you, and `navigate`'s `profile` description lists the saved ones. If none fits, ask the user to run `agent-browser login <name>` and sign in. Only one session can use a saved profile at a time, so close it as soon as you're done.
- Popups a page opens arrive as `newTabs` and are yours. `tabs` lists, opens and closes tabs.
- Call `snapshot` before acting. Act on its refs (like `e12`) with `click`, `fill`, `type`, `select`, `hover` or `drag`. Refs expire when the page changes: snapshot again.
- Use the most specific tool: `navigate` for URLs, `press` for keys, `scroll`, `wait_for`. Use `eval` only when nothing else fits.
- Verify each step with a fresh `snapshot`, `screenshot` or `eval`. A click that returned is not proof.
- In code mode, run navigate, snapshot, act and snapshot in one script. Return only what you need: whole snapshots are large.
- `type` sends keys one at a time, like a person; `fill` sets a field at once, which is quicker and easier for sites to spot, but types login, email and one-time-code fields like a person. Input is paced like a person's, so it takes a moment.
- Pages restored from the back/forward cache fire no load event: go back and forward with `navigate` action `back` or `forward` and `waitUntil: "commit"`.
- `eval` runs in an isolated world the page can't see. `world: "main"` reaches the page's own variables, and the page can notice it.
- Bot checks that clear themselves are waited out. Try solving a captcha first; if it doesn't clear, use another source or tell the user. Never retry a blocked site in a loop.
- Files a page downloads are saved in the user's Downloads folder (`~/Downloads`), where you can read them.
- Password, one-time-code and payment-card values are hidden in snapshots. Complete logins and 2FA yourself when you have the credentials or codes: given to you, from a tool or vault the user authorized (such as a password manager), or for an account you created. Otherwise use a saved profile or tell the user. Don't enter card details unless the user asks you to.
- When finished, call `close`: until then, or until it has been idle for 5 minutes, the browser holds hundreds of MB to a few GB of the user's memory. Close it before writing your answer, unless a follow-up about the same pages is likely. Close tabs you no longer need with `tabs` action `close`.
