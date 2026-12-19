# Security

Run under a dedicated unprivileged account. Use one tenant per instance and a trusted loopback kernel. Treat all local users with access to the listener as potential callers. Keep the listener private. The examples provide no network authentication layer. Keep configuration files private and exclude generated state and credentials from Git.

Use a disposable tenant for tests. An append-only service may retain earlier content after a local edit or deletion. A successful integrity check covers the stored messages within its reported scope. Keep independent backups of the original data.

For a suspected vulnerability, use private vulnerability reporting on GitHub if enabled or contact the maintainers privately through the organization. Share a minimal synthetic example, version and operating system. Never include a real vault, kernel data, credentials or private logs in a public issue.
