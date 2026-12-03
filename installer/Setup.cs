using System;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;

[assembly: AssemblyTitle("kou movement")]
[assembly: AssemblyProduct("kou movement")]
[assembly: AssemblyFileVersion("0.3.2.0")]

internal static class Setup
{
    private const string Product = "kou movement";
    private const string UninstallKey = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\kou-movement";
    private const string MutexName = @"Local\kou-movement-setup";
    private const string Uninstaller = "Uninstall.exe";
    private static readonly string InstallDir = Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs", Product);
    private static readonly string[] ApplicationFiles = { "kou-movement.exe", "kou-cli.exe", "OFL.txt" };
    private static readonly string[] Payload = { "kou-movement.exe", "kou-cli.exe", "OFL.txt", Uninstaller };

    [DllImport("shell32.dll")]
    private static extern void SHChangeNotify(int eventId, uint flags, IntPtr first, IntPtr second);

    [STAThread]
    private static int Main(string[] args)
    {
        bool quiet = Array.IndexOf(args, "--quiet") >= 0;
#if UNINSTALLER
        if (!string.Equals(Application.ExecutablePath, Path.Combine(InstallDir, Uninstaller),
            StringComparison.OrdinalIgnoreCase))
            return ShowError("インストール先にある Uninstall.exe を実行してください。", quiet);
        string question = "kou movement をアンインストールしますか？";
        string completed = "アンインストールが完了しました。";
#else
        string question = "現在のユーザーに kou movement をインストールしますか？\n\n" + InstallDir;
        string completed = "インストールが完了しました。\n\nエクスプローラーで対象を右クリックし、「その他のオプションを表示」から Copy / Move with kou movement を選べます。";
#endif
        if (!quiet && MessageBox.Show(question, Product, MessageBoxButtons.OKCancel,
                MessageBoxIcon.Question) != DialogResult.OK)
            return 2;

        try
        {
            using (var mutex = new Mutex(false, MutexName))
            {
                try
                {
                    if (!mutex.WaitOne(0)) throw new IOException("別のセットアップが実行中です。");
                }
                catch (AbandonedMutexException) { }
                try
                {
                    if (Directory.Exists(InstallDir) &&
                        (File.GetAttributes(InstallDir) & FileAttributes.ReparsePoint) != 0)
                        throw new IOException("インストール先が再解析ポイントを参照しています。");
#if UNINSTALLER
                    Uninstall();
#else
                    Install();
#endif
                    SHChangeNotify(0x08000000, 0, IntPtr.Zero, IntPtr.Zero);
                }
                finally { mutex.ReleaseMutex(); }
            }
            if (!quiet) MessageBox.Show(completed, Product);
            return 0;
        }
        catch (Exception error)
        {
            return ShowError(error.Message, quiet);
        }
    }

    private static int ShowError(string message, bool quiet)
    {
        if (quiet) Console.Error.WriteLine(message);
        else MessageBox.Show(message, Product, MessageBoxButtons.OK, MessageBoxIcon.Error);
        return 1;
    }

    private static bool IsRegistered()
    {
        using (RegistryKey key = Registry.CurrentUser.OpenSubKey(UninstallKey))
            return key != null && string.Equals(key.GetValue("InstallLocation") as string,
                InstallDir, StringComparison.OrdinalIgnoreCase);
    }

    private static string Quote(string path) { return "\"" + path + "\""; }

    private static void ContextMenu(bool install)
    {
        string executable = Path.Combine(InstallDir, ApplicationFiles[0]);
        string app = Quote(executable);
        foreach (string operation in new[] { "copy", "move" })
        {
            string id = operation == "copy" ? "{23F73C8F-80DA-4766-AA4F-D55D8FC52946}" :
                "{1EF07291-D264-4C43-A8EE-0939CE14A772}";
            string classKey = @"Software\Classes\CLSID\" + id;
            string serverCommand = app + " --explorer-" + operation;
            string path = @"Software\Classes\AllFilesystemObjects\shell\kou-movement-" + operation;

            if (install)
            {
                using (RegistryKey server = Registry.CurrentUser.CreateSubKey(classKey + @"\LocalServer32"))
                {
                    server.SetValue("", serverCommand);
                    server.SetValue("ServerExecutable", executable);
                }
                using (RegistryKey verb = Registry.CurrentUser.CreateSubKey(path))
                using (RegistryKey drop = verb.CreateSubKey("DropTarget"))
                {
                    verb.SetValue("", operation == "copy" ? "Copy with kou movement" : "Move with kou movement");
                    verb.SetValue("MultiSelectModel", "Player");
                    verb.SetValue("NeverDefault", "");
                    verb.SetValue("Icon", app + ",0");
                    drop.SetValue("CLSID", id);
                }
            }
            else
            {
                if (RegistryValueMatches(path + @"\DropTarget", "CLSID", id))
                    Registry.CurrentUser.DeleteSubKeyTree(path, false);
                if (RegistryValueMatches(classKey + @"\LocalServer32", "", serverCommand))
                    Registry.CurrentUser.DeleteSubKeyTree(classKey, false);
            }

            foreach (string type in new[] { "*", "Directory" })
            {
                string legacy = @"Software\Classes\" + type + @"\shell\kou-movement-" + operation;
                if (RegistryValueMatches(legacy + @"\command", "", app + " " + operation + " \"%1\""))
                    Registry.CurrentUser.DeleteSubKeyTree(legacy, false);
            }
        }
    }

    private static bool RegistryValueMatches(string path, string name, string value)
    {
        using (RegistryKey key = Registry.CurrentUser.OpenSubKey(path))
            return key != null && string.Equals(key.GetValue(name) as string, value, StringComparison.OrdinalIgnoreCase);
    }

    private static void Install()
    {
        bool upgrading = IsRegistered();
        Directory.CreateDirectory(InstallDir);
        foreach (string name in Payload)
        {
            string existing = Path.Combine(InstallDir, name);
            if (File.Exists(existing) &&
                (!upgrading || (File.GetAttributes(existing) & FileAttributes.ReparsePoint) != 0))
                throw new IOException("既存ファイルを置き換えられません。 " + existing);
        }

        string stage = Path.Combine(InstallDir, ".setup-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(stage);
        int committed = 0;
        bool preserveBackups = false;
        try
        {
            foreach (string name in Payload)
            {
                using (Stream payload = Assembly.GetExecutingAssembly().GetManifestResourceStream(name))
                using (FileStream file = File.Create(Path.Combine(stage, name)))
                {
                    if (payload == null) throw new IOException("インストールファイルがありません。 " + name);
                    payload.CopyTo(file);
                }
            }
            foreach (string name in Payload)
            {
                string target = Path.Combine(InstallDir, name);
                string ready = Path.Combine(stage, name);
                if (File.Exists(target)) File.Replace(ready, target, ready + ".old");
                else File.Move(ready, target);
                committed++;
            }
            using (RegistryKey key = Registry.CurrentUser.CreateSubKey(UninstallKey))
            {
                key.SetValue("DisplayName", Product);
                key.SetValue("DisplayVersion", "0.3.2");
                key.SetValue("InstallLocation", InstallDir);
                key.SetValue("DisplayIcon", Quote(Path.Combine(InstallDir, ApplicationFiles[0])) + ",0");
                key.SetValue("UninstallString", Quote(Path.Combine(InstallDir, Uninstaller)));
                key.SetValue("QuietUninstallString", Quote(Path.Combine(InstallDir, Uninstaller)) + " --quiet");
                key.SetValue("NoModify", 1, RegistryValueKind.DWord);
                key.SetValue("NoRepair", 1, RegistryValueKind.DWord);
            }
            ContextMenu(true);
        }
        catch
        {
            try
            {
                while (committed > 0)
                {
                    string name = Payload[--committed];
                    string target = Path.Combine(InstallDir, name);
                    string backup = Path.Combine(stage, name + ".old");
                    if (File.Exists(backup)) File.Replace(backup, target, null);
                    else File.Delete(target);
                }
                if (!upgrading)
                {
                    ContextMenu(false);
                    if (IsRegistered()) Registry.CurrentUser.DeleteSubKeyTree(UninstallKey, false);
                }
            }
            catch
            {
                preserveBackups = true;
                throw new IOException("セットアップを復旧できませんでした。バックアップ先 " + stage);
            }
            throw;
        }
        finally
        {
            if (!preserveBackups)
            {
                foreach (string name in Payload)
                {
                    File.Delete(Path.Combine(stage, name));
                    File.Delete(Path.Combine(stage, name + ".old"));
                }
                Directory.Delete(stage);
            }
        }
    }

    private static void Uninstall()
    {
        if (!IsRegistered()) throw new IOException("このユーザーのインストール情報が見つかりません。");

        foreach (string name in ApplicationFiles)
        {
            string path = Path.Combine(InstallDir, name);
            if (File.Exists(path))
                using (File.Open(path, FileMode.Open, FileAccess.Read, FileShare.None)) { }
        }
        StartCleanup();
        foreach (string name in ApplicationFiles) File.Delete(Path.Combine(InstallDir, name));
        ContextMenu(false);
        Registry.CurrentUser.DeleteSubKeyTree(UninstallKey, false);
    }

    private static void StartCleanup()
    {
        // The running uninstaller can only be removed after its process exits.
        string exe = Literal(Path.Combine(InstallDir, Uninstaller));
        string dir = Literal(InstallDir);
        string command = "$process = Get-Process -Id " + Process.GetCurrentProcess().Id
            + " -ErrorAction SilentlyContinue; if ($process) { $process.WaitForExit() }; "
            + "$mutex = [Threading.Mutex]::new($false,'" + MutexName + "'); "
            + "try { try { $null = $mutex.WaitOne() } catch [Threading.AbandonedMutexException] {};"
            + "if (!(Test-Path -LiteralPath 'HKCU:\\" + UninstallKey + "')) { "
            + "[IO.File]::Delete('" + exe + "'); "
            + "if ([IO.Directory]::Exists('" + dir + "') -and "
            + "!@(Get-ChildItem -LiteralPath '" + dir + "' -Force).Count) "
            + "{ [IO.Directory]::Delete('" + dir + "') } } "
            + "} finally { $mutex.ReleaseMutex(); $mutex.Dispose() }";
        var cleanup = new ProcessStartInfo(Path.Combine(Environment.SystemDirectory,
            @"WindowsPowerShell\v1.0\powershell.exe"),
            "-NoLogo -NoProfile -NonInteractive -EncodedCommand " + Convert.ToBase64String(Encoding.Unicode.GetBytes(command)));
        cleanup.UseShellExecute = false;
        cleanup.CreateNoWindow = true;
        using (Process process = Process.Start(cleanup))
        {
            if (process == null) throw new IOException("アンインストールの後処理を起動できませんでした。");
        }
    }

    private static string Literal(string value) { return value.Replace("'", "''"); }
}





