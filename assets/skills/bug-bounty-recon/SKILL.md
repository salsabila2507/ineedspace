---
name: bug-bounty-recon
description: Recon order for a new program. Scope first, surface second, depth third.
---

# Bug bounty recon

1. Read the program scope and rules completely before touching anything.
2. Map the surface: domains, APIs, auth flows, roles, billing, integrations, webhooks, file handling.
3. Note what is out of scope and what needs a test account; create test accounts only where the program allows, and report each creation.
4. Rank lanes by impact: auth bypass, account takeover, payment logic, tenant isolation, RCE chains, then the rest.
5. Keep a checkpoint log per program: who reconned, how deep, found or not, date.
6. Every candidate signal goes through the NULL200OK gate before it is called a finding.
