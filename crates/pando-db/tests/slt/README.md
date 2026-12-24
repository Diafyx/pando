# sqllogictest scripts

`tests/sqllogictest.rs` runs these scripts through the branch VFS. They are copied unchanged from SQLite's [sqllogictest](https://www.sqlite.org/sqllogictest), through the git mirror [gregrahn/sqllogictest](https://github.com/gregrahn/sqllogictest):

- `select1.test` and `select2.test` are `test/select1.test` and `test/select2.test`.
- `evidence_<name>.test` is `test/evidence/<name>.test`, for every file in that folder.

## License

sqllogictest is by D. Richard Hipp. Its `COPYRIGHT.md` says:

> Copyright © 2008 D. Richard Hipp
>
> This program is free software. As far as the author is concerned, you can redistribute it and/or modify the code as you see fit. No attribution is required. Use whichever of the following license terms best applies to your situation.
>
> 1. GNU General Public License
> 2. BSD License
> 3. MIT License
> 4. CC0 License
>
> This program is distributed in the hope that it will be useful, but without any warranty; without even the implied warranty of merchantability or fitness for a particular purpose.

pando uses these scripts under the MIT terms. They are test data only: they are not in the published crate.
