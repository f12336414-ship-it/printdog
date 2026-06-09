@echo off
setlocal

set "SCRIPT_DIR=%~dp0"
set "PS1_SCRIPT=%SCRIPT_DIR%continuous_txt_print_to_pdf.ps1"

if /I "%~1"=="/?" goto usage
if /I "%~1"=="-h" goto usage
if /I "%~1"=="--help" goto usage
if "%~1"=="" goto interactive

if not exist "%PS1_SCRIPT%" (
    echo PowerShell script not found: "%PS1_SCRIPT%"
    exit /b 1
)

powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS1_SCRIPT%" %*
set "EXIT_CODE=%ERRORLEVEL%"

echo.
echo finished, exit code: %EXIT_CODE%
pause
exit /b %EXIT_CODE%

:interactive
if not exist "%PS1_SCRIPT%" (
    echo PowerShell script not found: "%PS1_SCRIPT%"
    pause
    exit /b 1
)

echo Continuous TXT print test
echo.
set /p "PRINTER=Printer name [PDFCreator01]: "
if "%PRINTER%"=="" set "PRINTER=PDFCreator01"

set /p "TEXT_FILE=TXT file path, or leave blank to type text: "
set "TEXT_FILE=%TEXT_FILE:"=%"

if "%TEXT_FILE%"=="" (
    set /p "TEXT_VALUE=Text to print [default test text]: "
) else (
    set "TEXT_VALUE="
)

set /p "ITERATIONS=Iterations, 0 means infinite [0]: "
if "%ITERATIONS%"=="" set "ITERATIONS=0"

set /p "PARALLELISM=Parallel tasks [2]: "
if "%PARALLELISM%"=="" set "PARALLELISM=2"

set /p "MAX_RETRIES=Max retries for each document [3]: "
if "%MAX_RETRIES%"=="" set "MAX_RETRIES=3"

set /p "VERIFY=Wait for Windows print result? Y/N [Y]: "
if "%VERIFY%"=="" set "VERIFY=Y"
if /I "%VERIFY%"=="N" (
    set "VERIFY_ARG="
) else (
    set "VERIFY_ARG=-VerifyPrintService"
)

set /p "PDF_OUT_DIR=PDF output folder to delete completed PDFs, blank keeps PDFs: "
set "PDF_OUT_DIR=%PDF_OUT_DIR:"=%"

echo.
if "%PDF_OUT_DIR%"=="" (
    if "%TEXT_FILE%"=="" (
        powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS1_SCRIPT%" -PrinterName "%PRINTER%" -Text "%TEXT_VALUE%" -Iterations %ITERATIONS% -Parallelism %PARALLELISM% -MaxRetries %MAX_RETRIES% %VERIFY_ARG%
    ) else (
        powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS1_SCRIPT%" -PrinterName "%PRINTER%" -TextFile "%TEXT_FILE%" -Iterations %ITERATIONS% -Parallelism %PARALLELISM% -MaxRetries %MAX_RETRIES% %VERIFY_ARG%
    )
) else (
    if "%TEXT_FILE%"=="" (
        powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS1_SCRIPT%" -PrinterName "%PRINTER%" -Text "%TEXT_VALUE%" -Iterations %ITERATIONS% -Parallelism %PARALLELISM% -MaxRetries %MAX_RETRIES% %VERIFY_ARG% -PdfOutDir "%PDF_OUT_DIR%" -DeletePrintedPdf
    ) else (
        powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS1_SCRIPT%" -PrinterName "%PRINTER%" -TextFile "%TEXT_FILE%" -Iterations %ITERATIONS% -Parallelism %PARALLELISM% -MaxRetries %MAX_RETRIES% %VERIFY_ARG% -PdfOutDir "%PDF_OUT_DIR%" -DeletePrintedPdf
    )
)
set "EXIT_CODE=%ERRORLEVEL%"

echo.
echo finished, exit code: %EXIT_CODE%
pause
exit /b %EXIT_CODE%

:usage
echo Usage:
echo   %~nx0 -PrinterName "PDFCreator01" -Text "test text" -Iterations 0 -Parallelism 2 -VerifyPrintService
echo.
echo Common examples:
echo   %~nx0 -DryRun -Iterations 2 -Parallelism 2 -Text "dry run"
echo   %~nx0 -PrinterName "PDFCreator01" -TextFile C:\temp\payload.txt -Iterations 0 -Parallelism 2 -VerifyPrintService
echo   %~nx0 -PrinterName "PDFCreator01" -TextFile C:\temp\payload.txt -Iterations 0 -Parallelism 2 -VerifyPrintService -PdfOutDir C:\temp\pdf-out -DeletePrintedPdf
echo.
echo Press any key to close.
pause >nul
exit /b 0
