---
title: Release process
tags: [release, shipping]
---
# Release process

## Versioning
We bump the minor version for features and the patch version for fixes.

## Signing
Windows installers are signed with the hardware token kept in the office safe.
macOS builds are notarized before upload.

## Rollback
If a release breaks startup, republish the previous build and mark the bad one withdrawn.
