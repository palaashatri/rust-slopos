# VM hostile review

How SLOPOS is reviewed in a virtual machine, as a user would use it. The review
boots the **live ISO that CI built from the merged tree** and drives it only through
the screen and the keyboard and mouse. It does not read guest files or memory.

## Tools

- `scripts/qa/vm-review.sh start ISO [WORKDIR]` boots the ISO under QEMU (KVM when
  usable, 4 GB RAM, 4 CPUs, a blank 8 GB disk, user-mode networking, a USB tablet, an
  HDA sound device with no host audio). `stop` powers it off.
- `scripts/qa/vmctl.py` talks to the VM's QMP socket: `screenshot`, `key`, `type`,
  `move`, `click`, `dblclick`, `drag`, `scroll`, `wait`. Pixel coordinates are those of
  the screenshots.
- `scripts/qa/vmctl.py` and the screenshots are the whole interface. A report says what
  was seen on the screen and what was done to cause it.

## What is exercised

The review follows the user stories in [the P1 release plan](p1-x11-release.md) and
adds ordinary desktop use: the browser, the terminal, a game, editing and saving a
document, screenshots, other user accounts, and the applications and fixes merged in
PR #74. Performance is measured as what a user waits for: boot to desktop, first
launch of each application, and responsiveness while an application is busy.

## Evidence

Screenshots and the user stories tried, with their results, are recorded in
[VM review results](vm-review-results.md). Findings that need fixing are filed as
GitHub issues, one per finding, each with the steps, what was expected, what
happened, and a screenshot reference.
