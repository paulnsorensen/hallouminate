---
type: Runbook
title: Recover a stalled carrier import
description: What to do when parcel tracking stops updating overnight.
tags: [oncall, incident]
---
# Before you start

Ask the carrier desk whether a strike or a public holiday explains the silence.
Do not restart the job while its lock file is younger than one hour.

# Steps

1. Delete the lock file.
2. Start the job for the last good day.
3. Compare the row count with the count of the week before.
