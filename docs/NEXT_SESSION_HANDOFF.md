# NEXT SESSION HANDOFF

This handoff file used to describe the legacy Windows IPP endpoint. That branch
has been removed.

Current product direction:

- Windows system printing uses the PrintDog v4 driver and the local named pipe.
- REST and local-file submission remain daemon sources.
- Future Linux support should be added as a separate CUPS/source adapter that
  creates jobs through `JobService::create_job`.
- Historical implementation notes live in git history; deployment-facing docs
  are now `docs/DEPLOYMENT.md`, `docs/WINDOWS_PRODUCTION_TEST.md`, and
  `docs/V4_TROUBLESHOOTING.md`.
