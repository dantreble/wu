Wu with Unreal Engine support, for 64-bit Windows
=================================================

You need Unreal Engine, and the Visual Studio C++ tools it builds with.
Wu downloads the CodeLLDB debugger the first time it needs it.

1. Unzip this folder where you want to keep it.
2. Run install.cmd. It installs the Unreal extension and adds the "bin" folder
   to your PATH. Windows may warn you, because the programs are not signed.
3. In a new terminal:

       wu-unreal open C:\path\to\Game.uproject

   To navigate into engine code as well, add --engine-folder.

The first open indexes the project and the engine modules it uses, which can
take a while. F4 in Wu starts the Unreal Editor under the debugger.

Optional: "wu-unreal register" adds "Open with Wu" to the Explorer menu of
.uproject files.

This is a development build. It never updates itself, and it shares settings
with any other Wu on this PC. To remove it, run "install.cmd -Uninstall" and
delete this folder.

Wu is licensed under the GPL; see LICENSE-GPL and SOURCE.txt. Its clangd is a
modified build of LLVM's; see bin\clangd\LICENSE.TXT.
