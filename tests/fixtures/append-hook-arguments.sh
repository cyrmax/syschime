#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# SPDX-FileCopyrightText: 2026 Kirill Belousov

printf '%s\000' "$@" >> "$0.out"
