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
            if (code.matches("CONFIG|KEYSTORE|TLS|LOGIN|PARAMETER|QUERY|LIMIT|PROTOCOL|DRIVER"))
                System.err.println("Always Encrypted fixture bridge failed at " + code);
        }
        if (tag != expected) throw new IOException();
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
        String[] profile = new String[13];
        var source = new DataInputStream(System.in);
        for (int i = 0; i < profile.length; i++) profile[i] = read(source);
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
                command(out, in, "INSERT INTO dbo.dbunk_ae_fixture (id,secret,quantity) VALUES (1,?,?)",
                        "nvarchar", "fixture \u03c0", "int", "42");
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
            System.exit(1);
        }
    }
}
