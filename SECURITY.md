# Security Policy

## Reporting a Vulnerability

Please report security issues privately via [GitHub Security Advisories](https://github.com/Ralle1976/tangolens/security/advisories/new) instead of opening a public issue.

Include:
- Affected version or commit SHA
- Minimal reproduction steps
- Expected vs. actual behavior and impact

## Security Boundaries

TangoLens is designed for local, offline filesystem inspection:
- **Archive previews**: ZIP inspection reads central-directory headers only (`by_index_raw`) without extracting files. TAR/TAR.GZ header walking stops at 16 MiB and all previews cap entries at 500 with a `100x` expansion heuristic warning.
- **Windows shell actions**: `Open` and `Reveal in Explorer` invoke `explorer.exe` directly without `cmd.exe` and reject empty inputs, control characters, embedded quotes, URI schemes, and NTFS alternate data streams.
- **Deletions**: Destructive cleanup moves files to the OS Recycle Bin via `trash` rather than unlinking permanently.
