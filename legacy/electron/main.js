const { app, BrowserWindow, ipcMain, session } = require('electron');
const path = require('path');

let win = null;

function createWindow () {
    win = new BrowserWindow({
        width: 1200,
        height: 800,
        title: "JN-Quake",
        backgroundColor: '#00000000',
        frame: false,
        transparent: true,
        hasShadow: false,
        autoHideMenuBar: true,
        webPreferences: {
            nodeIntegration: true,
            contextIsolation: false,
            webSecurity: false
        }
    });

    win.loadFile('index.html');

    win.on('maximize', () => win.webContents.send('window-maximized', true));
    win.on('unmaximize', () => win.webContents.send('window-maximized', false));
    win.on('closed', () => { win = null; });
}

// --- Custom titlebar controls ---
ipcMain.on('window-minimize', () => win?.minimize());
ipcMain.on('window-maximize-toggle', () => {
    if (!win) return;
    if (win.isMaximized()) win.unmaximize(); else win.maximize();
});
ipcMain.on('window-close', () => win?.close());

app.whenReady().then(async () => {
    // Purge corrupted HTTP disk cache entries to eliminate "Critical error found -8"
    try {
        if (session.defaultSession) {
            await session.defaultSession.clearCache();
        }
    } catch (e) {}

    createWindow();

    app.on('activate', () => {
        if (BrowserWindow.getAllWindows().length === 0) {
            createWindow();
        }
    });
});

app.on('window-all-closed', () => {
    if (process.platform !== 'darwin') {
        app.quit();
    }
});