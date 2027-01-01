---
name: null200ok
description: PoC gate for bug bounty hunting. A finding is only raised with a real, repeatable proof of concept.
---

# NULL200OK gate

A finding may only be raised when all of these hold:

1. Real, repeatable PoC, not just code reading or model state.
2. Exact reproduction steps, output before and after, impact in one sentence.
3. Random marker of 8+ characters, baseline checked first so there is no natural collision.
4. A 200 response with the same body is not a bypass. Compare baseline body against test body.
5. High or Critical findings are reproduced through two independent paths.
6. Counterevidence is searched for first. If it kills the finding, record the signal and the counterevidence; never silently drop it.
7. Passes the 7-question gate: usable now with exact steps, impact on the program's accepted list, root cause in production scope, no admin action needed, not a known duplicate, impact proven not merely possible, not on the never-submit list.

Rules that always apply:

- Never submit, email, or upload anything in the owner's name before the owner sees the exact material and says go.
- CAPTCHA and brute force follow program scope and own test accounts only.
- Payout never to a limited PayPal; bank/wire, Wise, or crypto.
- Test account passwords are created by the agent and stored in hunt-evidence/secrets.md with mode 600.
