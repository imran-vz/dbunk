// Disposable loopback SQL Server only. The fixture owns a fresh key alias
// and uses the production bridge itself for provisioning and binding.
import com.microsoft.sqlserver.jdbc.SQLServerColumnEncryptionJavaKeyStoreProvider;
import java.io.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.security.SecureRandom;
import java.util.Arrays;
import java.util.HexFormat;
import java.util.concurrent.TimeUnit;
import java.util.logging.LogManager;

public final class AlwaysEncryptedFixture {
    private static void send(DataOutputStream out, String value) throws IOException {
        byte[] bytes = value.getBytes(StandardCharsets.UTF_8);
        out.writeInt(bytes.length);
        out.write(bytes);
    }

    private static String read(DataInputStream in) throws IOException {
        int n = in.readInt();
        if (n < 0 || n > 65536) throw new IOException();
        byte[] bytes = new byte[n];
        in.readFully(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    private static void expect(DataInputStream in, int expected) throws IOException {
        int tag = in.read();
        if (tag == 'E') {
            String code = read(in);
            if (code.matches("CONFIG|KEYSTORE|TLS|LOGIN|PARAMETER|QUERY|LIMIT|PROTOCOL|DRIVER|VAULT|ENCLAVE"))
                System.err.println("Always Encrypted fixture bridge failed at " + code);
        }
        if (tag != expected) {
            System.err.println("Unexpected fixture frame " + tag + ", expected " + expected);
            throw new IOException();
        }
    }

    private static void command(DataOutputStream out, DataInputStream in, String sql,
                                String... bindings) throws IOException {
        send(out, sql);
        out.writeInt(bindings.length / 2);
        for (String value : bindings) send(out, value);
        out.flush();
        expect(in, 'D');
    }

    private static void provision(String helperPath) throws Exception {
        String[] profile = new String[18];
        var source = new DataInputStream(System.in);
        for (int i = 0; i < profile.length; i++) profile[i] = read(source);
        // The fixture supplies one complete login and closes stdin. Catch
        // drift before a helper waits for fields we forgot to forward.
        if (source.read() != -1) throw new IOException("Unexpected login fields");
        if (!(profile[0].equals("127.0.0.1") || profile[0].equals("localhost"))
                || !profile[9].matches("[a-zA-Z0-9._-]{1,128}")) throw new IOException();
        var provider = new SQLServerColumnEncryptionJavaKeyStoreProvider(
            profile[7], profile[8].toCharArray());
        byte[] cek = new byte[32];
        new SecureRandom().nextBytes(cek);
        String encrypted;
        try {
            encrypted = HexFormat.of().formatHex(
                provider.encryptColumnEncryptionKey(profile[9], "RSA_OAEP", cek));
        } finally {
            Arrays.fill(cek, (byte) 0);
        }
        String java = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        var helper = new ProcessBuilder(java, "-Xmx256m", "-cp", System.getProperty("java.class.path"),
                                        "--source", "17", helperPath);
        helper.environment().clear();
        helper.redirectError(ProcessBuilder.Redirect.DISCARD);
        Process process = helper.start();
        try {
            try (var out = new DataOutputStream(process.getOutputStream());
                 var in = new DataInputStream(process.getInputStream())) {
                for (String field : profile) send(out, field);
                out.flush();
                expect(in, 'K');
                command(out, in, "CREATE COLUMN MASTER KEY dbunk_ae_cmk WITH (" +
                    "KEY_STORE_PROVIDER_NAME = N'MSSQL_JAVA_KEYSTORE', KEY_PATH = N'" + profile[9] + "')");
                command(out, in, "CREATE COLUMN ENCRYPTION KEY dbunk_ae_cek WITH VALUES (" +
                    "COLUMN_MASTER_KEY = dbunk_ae_cmk, ALGORITHM = 'RSA_OAEP', ENCRYPTED_VALUE = 0x" +
                    encrypted + ")");
                command(out, in, """
                    CREATE TABLE dbo.dbunk_ae_fixture (
                        id int NOT NULL PRIMARY KEY,
                        secret nvarchar(64) COLLATE Latin1_General_BIN2 ENCRYPTED WITH (
                            COLUMN_ENCRYPTION_KEY = dbunk_ae_cek,
                            ENCRYPTION_TYPE = DETERMINISTIC,
                            ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256') NULL,
                        quantity int ENCRYPTED WITH (
                            COLUMN_ENCRYPTION_KEY = dbunk_ae_cek,
                            ENCRYPTION_TYPE = RANDOMIZED,
                            ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256') NOT NULL)
                    """);
                String cipher = " ENCRYPTED WITH (COLUMN_ENCRYPTION_KEY = dbunk_ae_cek," +
                    " ENCRYPTION_TYPE = RANDOMIZED, ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256') NULL";
                command(out, in, "CREATE TABLE dbo.dbunk_ae_types (id int NOT NULL PRIMARY KEY," +
                    "amount decimal(38,9)" + cipher + ", exact_n numeric(5,3)" + cipher +
                    ", day_value date" + cipher + ", point_in_time datetime2(7)" + cipher +
                    ", local_offset datetimeoffset(7)" + cipher + ", byte_value tinyint" + cipher +
                    ", short_value smallint" + cipher + ", measurement real" + cipher +
                    ", estimate float" + cipher + ", stamp datetime" + cipher +
                    ", bill money" + cipher + ", small_bill smallmoney" + cipher +
                    ", short_day smalldatetime" + cipher + ", wall time(7)" + cipher + ")");
                command(out, in, "INSERT INTO dbo.dbunk_ae_fixture (id,secret,quantity) VALUES (1,?,?)",
                        "nvarchar", "fixture \u03c0", "int", "42");
            }
            if (!process.waitFor(10, TimeUnit.SECONDS) || process.exitValue() != 0) throw new IOException();
        } finally {
            if (process.isAlive()) process.destroyForcibly();
        }
        rejectToken(helper, profile);
        vaultRoundTrip(helper, profile, provider, encrypted);
    }

    // The disposable Developer server has no Entra provider. A token
    // login must fail at authentication and never retry as a SQL login.
    private static void rejectToken(ProcessBuilder helper, String[] profile) throws Exception {
        String[] token = profile.clone();
        token[3] = "";
        token[4] = "synthetic.local.fixture";
        token[14] = "token";
        Process child = helper.start();
        try (var out = new DataOutputStream(child.getOutputStream());
             var in = new DataInputStream(child.getInputStream())) {
            for (String field : token) send(out, field);
            out.flush();
            if (in.read() != 'E' || !read(in).equals("LOGIN"))
                throw new IOException("Unexpected token response");
        } finally {
            if (child.isAlive()) child.destroyForcibly();
            child.waitFor(5, TimeUnit.SECONDS);
        }
    }

    // Production JDBC driver and callback protocol, with a local keystore
    // standing in for the cloud service. No Azure or CLI access in this process.
    private static void vaultRoundTrip(ProcessBuilder helper, String[] profile,
            SQLServerColumnEncryptionJavaKeyStoreProvider local, String encrypted) throws Exception {
        String alias = profile[9];
        String key = "https://fixture.vault.azure.net/keys/orders/0123456789abcdef0123456789abcdef";
        profile[7] = "AZURE_KEY_VAULT";
        profile[8] = "";
        profile[9] = key;
        Process process = helper.start();
        try {
            try (var out = new DataOutputStream(process.getOutputStream());
                 var in = new DataInputStream(process.getInputStream())) {
                for (String field : profile) send(out, field);
                out.flush();
                expect(in, 'K');
                command(out, in, "CREATE COLUMN MASTER KEY fixture_vault_cmk WITH (" +
                    "KEY_STORE_PROVIDER_NAME = N'AZURE_KEY_VAULT', KEY_PATH = N'" + key + "')");
                command(out, in, "CREATE COLUMN ENCRYPTION KEY fixture_vault_cek WITH VALUES (" +
                    "COLUMN_MASTER_KEY = fixture_vault_cmk, ALGORITHM = 'RSA_OAEP', ENCRYPTED_VALUE = 0x" +
                    encrypted + ")");
                command(out, in, """
                    CREATE TABLE dbo.vault_probe (
                        amount int ENCRYPTED WITH (COLUMN_ENCRYPTION_KEY = fixture_vault_cek,
                            ENCRYPTION_TYPE = RANDOMIZED,
                            ALGORITHM = 'AEAD_AES_256_CBC_HMAC_SHA_256') NOT NULL)
                    """);
                send(out, "INSERT INTO dbo.vault_probe VALUES (?)");
                out.writeInt(1);
                send(out, "int");
                send(out, "715");
                out.flush();
                byte[] expected = HexFormat.of().parseHex(encrypted);
                int requests = 0;
                boolean queried = false;
                // A CEK request can precede a result header or follow it
                // when the first encrypted column is actually read.
                for (int frame : new int[] {'D', 'H', 'R', 'D'}) {
                    int tag;
                    while ((tag = in.read()) == 'V') {
                        expect(in, 'U');
                        if (++requests > 4 || in.readInt() != expected.length ||
                                !Arrays.equals(expected, in.readNBytes(expected.length))) throw new IOException();
                        byte[] cek = local.decryptColumnEncryptionKey(alias, "RSA_OAEP", expected);
                        try {
                            out.writeInt(cek.length);
                            out.write(cek);
                            out.flush();
                        } finally {
                            Arrays.fill(cek, (byte) 0);
                        }
                    }
                    if (tag == 'E') {
                        String reason = read(in);
                        if (reason.matches("[A-Z_]{1,16}")) System.err.println("Vault fixture bridge failed at " + reason);
                    }
                    if (tag != frame) throw new IOException();
                    if (frame == 'D' && requests == 0) throw new IOException();
                    if (frame == 'D' && !queried) {
                        send(out, "SELECT amount FROM dbo.vault_probe");
                        out.writeInt(0);
                        out.flush();
                        queried = true;
                    } else if (frame == 'H') {
                        if (in.readInt() != 1 || !read(in).equals("amount")) throw new IOException();
                        read(in);
                    } else if (frame == 'R' && !read(in).equals("715")) {
                        throw new IOException();
                    }
                }
            }
            if (!process.waitFor(10, TimeUnit.SECONDS) || process.exitValue() != 0) throw new IOException();
        } finally {
            if (process.isAlive()) process.destroyForcibly();
        }
    }

    public static void main(String[] args) {
        try {
            LogManager.getLogManager().reset();
            provision(args[0]);
            System.out.write('K');
            System.out.flush();
        } catch (Throwable failure) {
            System.err.println("Unable to prepare disposable SQL Server encryption fixture");
            for (StackTraceElement frame : failure.getStackTrace()) {
                if (frame.getClassName().equals("AlwaysEncryptedFixture")) {
                    System.err.println(failure.getClass().getSimpleName() + " in " + frame.getMethodName() + " at line " + frame.getLineNumber());
                    break;
                }
            }
            System.exit(1);
        }
    }
}
