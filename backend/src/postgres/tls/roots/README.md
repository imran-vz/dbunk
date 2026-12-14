# Bundled provider roots

Root certificates of providers that sign server certificates with their own authority. `../bundled.rs` embeds these files and decides which server names each applies to. Add a file only when one certificate or bundle is shared by every customer of the provider and comes from the provider itself.

| File | Source | Fetched | SHA-256 of the file |
|---|---|---|---|
| `supabase-root-2021.pem` | `https://supabase-downloads.s3-ap-southeast-1.amazonaws.com/prod/ssl/prod-ca-2021.crt`, the file the Supabase dashboard offers under Database Settings | 2026-12-15 | `700723581420dd1ac98fd7e9ac529f0ef210eadcaf87fc868a3ad7d114c2f3b7` |
| `aws-rds-global-bundle.pem` | `https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem`, listed in the [RDS user guide](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/UsingWithRDS.SSL.html) for any commercial region | 2026-12-15 | `90a6f1a7978a1b1b096dca6c57511ca48d3b8cf052f8e704baf358f34ea2f21b` |

The Supabase root expires on 2031-04-26. Its certificate fingerprint is pinned in a test. The AWS bundle holds 114 roots; the earliest expires in 2061. AWS adds roots for new regions, so a new region fails verification until the bundle is refreshed.

## Refreshing

1. Download the file again from the source above over HTTPS.
2. Confirm it holds only `CERTIFICATE` blocks and read the subjects with `openssl x509`.
3. For Supabase, compare the new root with the one the dashboard offers and update the pinned fingerprint in `bundled.rs`.
4. Update this table, then run `just test`.

The Supabase root was checked on 2026-12-15 against three public shared pooler hosts. `../../testdata/supabase-pooler-chain.pem` is the chain one of them presented.
