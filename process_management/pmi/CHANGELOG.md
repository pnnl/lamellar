# Changelog

## 0.1.4

- PMI-1: the job id is no longer taken from `PMI_ID` or `PMIX_APPNUM`. Those variables hold a rank and an
  application number, not a job id, so a PE could report a wrong or rank-dependent job id (PMI-JOBID1). A unit
  test covers the lookup order.
- Source formatted with rustfmt (2024 style). No other code change since 0.1.3.

## 0.1.3

- Earlier releases: see the Lamellar repository history.
