# Third-party notices

SD Card Utility is licensed GPL-3.0-or-later (up to version 0.4.1: MIT). Parts of its design follow these projects.
No source code was copied, but their licences are reproduced here for credit and clarity.

## lwext4 (journal replay structure)
`src/fs/jbd2.rs` follows the scan / revoke / replay structure of lwext4's `ext4_journal.c`.

Copyright (c) 2015 Grzegorz Kostka (kostka.grzegorz@gmail.com)
Copyright (c) 2015 Kaho Ng (ngkaho1234@gmail.com)
All rights reserved.

Redistribution and use in source and binary forms, with or without modification, are permitted
provided that the following conditions are met:
- Redistributions of source code must retain the above copyright notice, this list of conditions
  and the following disclaimer.
- Redistributions in binary form must reproduce the above copyright notice, this list of
  conditions and the following disclaimer in the documentation and/or other materials provided
  with the distribution.
- The name of the author may not be used to endorse or promote products derived from this
  software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE AUTHOR "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING,
BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE
ARE DISCLAIMED. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF
SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF
THE POSSIBILITY OF SUCH DAMAGE.

## go-filesystems/ext4 (ext4 grow design)
`src/fs/ext4grow.rs` was designed after reading `resize.go` of github.com/go-filesystems/ext4
(BSD-3-Clause). No code copied.

## Reference only (GPL, not copied)
e2fsprogs (resize2fs, e2fsck), the Linux kernel (fs/ext4, fs/jbd2), TestDisk/PhotoRec,
GNU ddrescue, dosfstools and exfatprogs were read to understand on-disk formats and behaviour.
No code from them is included.
