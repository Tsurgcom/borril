# Dialogs

## Goal

Every question Borril asks a person goes through the one dialog shape and its two paths.

- **Terminal confirmations.** `/clear all` and restoring files on undo still confirm with a yes or no the terminal asks itself. Move them onto the stateless confirmation path, so an attached client and the SDKs get the same dialog.
- **Edit in approval dialogs.** Approval dialogs offer approve, approve and allow similar calls, and reject. Offer editing the call's arguments as an option where the client can edit, mapped onto the existing edit decision.

## Why

A confirmation only one client can show is one the others answer blind, or not at all. An approval that can only be approved or rejected makes a person reject a call they would have fixed.

## Done when

- `/clear all` and an undo that restores files are refused with a confirmation dialog over the protocol, and the terminal, Python and Rust repeat them with the answer.
- An approval dialog lists edit when the client supports it, and choosing it resumes the call with the edited arguments.
