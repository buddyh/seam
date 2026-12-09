# Security Policy

## Reporting a Vulnerability

Please do not open a public GitHub issue for a security problem.

Instead, report it privately using GitHub's private vulnerability reporting:

1. Go to the repository's **Security** tab.
2. Select **Advisories**, then **Report a vulnerability**.
3. Include:
   - the `seam` version or commit hash,
   - both operating systems and versions (macOS and Linux/Hyprland),
   - what access or position an attacker needs (unpaired LAN host, paired key, local user), and
   - steps to reproduce or a proof of concept.

## Supported Versions

While `seam` is pre-1.0, security fixes target only the latest release and `main`.

## Threat Model and Security Architecture

See [docs/SECURITY.md](docs/SECURITY.md) for the full threat model, peer trust model, decoder limits, file and socket permissions, audit findings, and channel security checklist.

Note that by design, a paired peer is trusted like a keyboard plugged into the machine, and a process running as the same local user can already inject input locally. Those are outside the vulnerability scope; see [docs/SECURITY.md](docs/SECURITY.md#trust-model-what-a-paired-peer-can-do) for details.
